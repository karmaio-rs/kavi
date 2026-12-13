use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::{
    Attribute, Data, DeriveInput, Fields, GenericParam, LitStr, Meta, Token, parse_quote, punctuated::Punctuated,
};

use crate::attributes;

/// Implements `Deserialize` and `Input` for a struct with named fields.
///
/// serde's derive can't be invoked from another derive, so the struct's
/// fields are copied into a hidden mirror that carries the same `serde`
/// attributes and derives `Deserialize`. The struct deserializes through the
/// mirror and moves its fields across, so the two can't drift apart.
pub(super) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let path = crate_path(&input.attrs)?;
    let name = &input.ident;
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            name,
            "Input requires a struct with named fields",
        ));
    };
    let Fields::Named(fields) = &data.fields else {
        return Err(syn::Error::new_spanned(
            name,
            "Input requires a struct with named fields",
        ));
    };
    if let Some(param) = input.generics.params.first() {
        let message = match param {
            GenericParam::Lifetime(_) => "Input can't borrow from the request, so it takes no lifetimes",
            GenericParam::Type(_) | GenericParam::Const(_) => "Input structs can't be generic",
        };
        return Err(syn::Error::new_spanned(param, message));
    }

    let mirror = format_ident!("__KaviInput{}", name, span = Span::mixed_site());
    let serde_path = LitStr::new(&quote!(#path::__private::serde).to_string(), Span::call_site());
    let (container, default) = container_attributes(&input.attrs)?;

    let mut members = Vec::new();
    let mut declarations = Vec::new();
    for (index, field) in fields.named.iter().enumerate() {
        let mut attrs = field.attrs.clone();
        let mut copied = attributes::configuration(&attrs)?;
        copied.extend(attributes::take_matching(&mut attrs, &["serde"])?);
        reject_field_options(&attrs)?;
        let configuration = attributes::configuration(&field.attrs)?;
        let ident = &field.ident;
        let ty = &field.ty;
        // A hygienic binding, so a unit struct or constant named like the
        // field can't turn the pattern into a constant pattern.
        let binding = format_ident!("__kavi_field_{index}", span = Span::mixed_site());
        declarations.push(quote!(#(#copied)* #ident: #ty));
        members.push(quote!(#(#configuration)* #ident: #binding));
    }

    let moved = quote!({ #(#members),* });
    let defaults = default.map(|default| {
        let source = match default {
            ContainerDefault::Trait => quote!(<#name as ::core::default::Default>::default()),
            ContainerDefault::Path(function) => quote!(#function()),
        };
        quote! {
            impl ::core::default::Default for #mirror {
                fn default() -> Self {
                    let #name #moved = #source;
                    Self #moved
                }
            }
        }
    });

    Ok(quote! {
        const _: () = {
            #[derive(#path::__private::serde::Deserialize)]
            #[serde(crate = #serde_path)]
            #(#container)*
            struct #mirror {
                #(#declarations),*
            }

            #defaults

            #[automatically_derived]
            impl<'de> #path::__private::serde::Deserialize<'de> for #name {
                fn deserialize<D>(deserializer: D) -> ::core::result::Result<Self, D::Error>
                where
                    D: #path::__private::serde::Deserializer<'de>,
                {
                    let #mirror #moved = <#mirror as #path::__private::serde::Deserialize<'de>>::deserialize(deserializer)?;
                    ::core::result::Result::Ok(Self #moved)
                }
            }

            #[automatically_derived]
            impl #path::http::input::Input for #name {}
        };
    })
}

/// How the struct fills fields its input leaves out, from a container-level `#[serde(default)]`.
enum ContainerDefault {
    Trait,
    Path(syn::ExprPath),
}

/// Returns the struct's `serde` attributes for the mirror, and its container default.
///
/// A container default produces the struct, not the mirror, so it's taken out
/// and the mirror gets a `Default` that converts the struct's default instead.
fn container_attributes(attrs: &[Attribute]) -> syn::Result<(Vec<Attribute>, Option<ContainerDefault>)> {
    let mut default = None;
    let mut copied = Vec::new();
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
        let mut retained = Vec::new();
        for meta in attr
            .meta
            .require_list()?
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?
        {
            let key = meta.path();
            if ["from", "try_from", "remote"].iter().any(|name| key.is_ident(name)) {
                return Err(syn::Error::new_spanned(
                    &meta,
                    "Input reads the struct's own fields; derive `Deserialize` directly to convert from another type",
                ));
            }
            if key.is_ident("default") {
                if default.is_some() {
                    return Err(syn::Error::new_spanned(&meta, "default may only be specified once"));
                }
                default = Some(match &meta {
                    Meta::Path(_) => ContainerDefault::Trait,
                    Meta::NameValue(value) => {
                        let syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(function),
                            ..
                        }) = &value.value
                        else {
                            return Err(syn::Error::new_spanned(
                                &value.value,
                                "expected a function path in quotes",
                            ));
                        };
                        ContainerDefault::Path(function.parse()?)
                    }
                    Meta::List(_) => {
                        return Err(syn::Error::new_spanned(
                            &meta,
                            "expected `default` or `default = \"path\"`",
                        ));
                    }
                });
                retained.push(parse_quote!(default));
            } else {
                retained.push(meta);
            }
        }
        if !retained.is_empty() {
            copied.push(parse_quote!(#[serde(#(#retained),*)]));
        }
    }
    // `serde` inside `cfg_attr` is copied as written.
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("cfg_attr")) {
        copied.extend(attributes::take_matching(&mut vec![attr.clone()], &["serde"])?);
    }
    Ok((copied, default))
}

/// Rejects field-level `#[input(..)]` options, which no version understands yet.
fn reject_field_options(attrs: &[Attribute]) -> syn::Result<()> {
    match attrs.iter().find(|attr| attr.path().is_ident("input")) {
        Some(attr) => Err(syn::Error::new_spanned(attr, "fields take no `input` options")),
        None => Ok(()),
    }
}

fn crate_path(attrs: &[Attribute]) -> syn::Result<syn::Path> {
    let mut options = attrs.iter().filter(|attr| attr.path().is_ident("input"));
    let Some(attr) = options.next() else {
        return Ok(parse_quote!(::kavi));
    };
    if let Some(duplicate) = options.next() {
        return Err(syn::Error::new_spanned(duplicate, "input may only be specified once"));
    }
    attributes::crate_path(attr.meta.require_list()?.tokens.clone())
}
