use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{Attribute, Data, DeriveInput, Expr, ExprLit, Fields, Lit, LitStr, Path, parse::Parser, parse_quote};

use crate::attributes;

pub(super) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let path = crate_path(&input.attrs)?;
    let name = &input.ident;
    let default = status(&input.attrs, &path)?;
    let body = match &input.data {
        Data::Struct(_) => match default {
            Some(status) => status,
            None => {
                return Err(syn::Error::new_spanned(
                    name,
                    "give the error its status with `#[status(..)]`, such as `#[status(409)]`",
                ));
            }
        },
        Data::Enum(data) => {
            let mut arms = Vec::new();
            for variant in &data.variants {
                let ident = &variant.ident;
                let configuration = attributes::configuration(&variant.attrs)?;
                let pattern = match variant.fields {
                    Fields::Named(_) => quote!(Self::#ident { .. }),
                    Fields::Unnamed(_) => quote!(Self::#ident(..)),
                    Fields::Unit => quote!(Self::#ident),
                };
                let Some(status) = status(&variant.attrs, &path)?.or_else(|| default.clone()) else {
                    return Err(syn::Error::new_spanned(
                        variant,
                        "give this variant a status with `#[status(..)]`, or give the enum a default `#[status(..)]`",
                    ));
                };
                arms.push(quote!(#(#configuration)* #pattern => #status,));
            }
            quote! {
                match self {
                    #(#arms)*
                }
            }
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(name, "HttpStatus requires a struct or an enum"));
        }
    };
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote_spanned! {name.span()=>
        #[automatically_derived]
        impl #impl_generics #path::error::HttpStatus for #name #type_generics #where_clause {
            #[inline]
            fn status(&self) -> #path::http::StatusCode {
                #body
            }
        }
    })
}

/// Reads `#[http_status(crate = "framework_alias")]`, defaulting to `::kavi`.
fn crate_path(attrs: &[Attribute]) -> syn::Result<Path> {
    let mut options = attrs.iter().filter(|attr| attr.path().is_ident("http_status"));
    let args = options
        .next()
        .map(|attr| attr.meta.require_list().map(|list| list.tokens.clone()))
        .transpose()?
        .unwrap_or_default();
    if let Some(attr) = options.next() {
        return Err(syn::Error::new_spanned(attr, "http_status may only be specified once"));
    }
    let mut path = None;
    syn::meta::parser(|meta| {
        if !meta.path.is_ident("crate") {
            return Err(meta.error("expected `crate = \"framework_alias\"`"));
        }
        if path.is_some() {
            return Err(meta.error("crate may only be specified once"));
        }
        path = Some(meta.value()?.parse::<LitStr>()?.parse::<Path>()?);
        Ok(())
    })
    .parse2(args)?;
    Ok(path.unwrap_or_else(|| parse_quote!(::kavi)))
}

/// Reads one `#[status(..)]` as an expression producing a `StatusCode`.
///
/// An integer literal must be a valid status code, checked during expansion.
/// Any other expression, such as `StatusCode::CONFLICT`, is used as written.
fn status(attrs: &[Attribute], path: &Path) -> syn::Result<Option<TokenStream>> {
    let mut statuses = attrs.iter().filter(|attr| attr.path().is_ident("status"));
    let Some(attr) = statuses.next() else {
        return Ok(None);
    };
    if let Some(attr) = statuses.next() {
        return Err(syn::Error::new_spanned(attr, "status may only be specified once"));
    }
    let expr: Expr = attr.parse_args()?;
    if let Expr::Lit(ExprLit {
        lit: Lit::Int(code), ..
    }) = &expr
    {
        let value: u16 = code
            .base10_parse()
            .map_err(|_| syn::Error::new_spanned(code, "a status code is a number from 100 to 999"))?;
        if !(100..=999).contains(&value) {
            return Err(syn::Error::new_spanned(
                code,
                "a status code is a number from 100 to 999",
            ));
        }
        return Ok(Some(quote! {
            match #path::http::StatusCode::from_u16(#value) {
                ::core::result::Result::Ok(status) => status,
                ::core::result::Result::Err(_) => ::core::unreachable!(),
            }
        }));
    }
    Ok(Some(quote!(#expr)))
}
