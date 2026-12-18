use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::{
    Attribute, Data, DeriveInput, Fields, GenericArgument, Index, LitStr, Member, PathArguments, Token, Type,
    parse::ParseStream, parse_quote, spanned::Spanned,
};

use crate::attributes;

pub(super) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let path = crate_path(&input.attrs)?;
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(&input.ident, "Section requires a struct"));
    };
    let name = &input.ident;
    let loader = format_ident!("__kavi_loader", span = Span::mixed_site());
    let mut loads = Vec::new();
    let mut initializers = Vec::new();
    for (index, field) in data.fields.iter().enumerate() {
        let spec = field_spec(&field.attrs, field.span())?;
        let ty = &field.ty;
        let local = format_ident!("__kavi_field_{index}", span = Span::mixed_site());
        let member = field
            .ident
            .clone()
            .map_or_else(|| Member::Unnamed(Index::from(index)), Member::Named);
        let configuration = attributes::configuration(&field.attrs)?;
        let FieldSpec {
            variable,
            default,
            separator,
        } = spec;
        if let Some(separator) = &separator
            && !is_list(ty)
        {
            return Err(syn::Error::new_spanned(
                separator,
                "`separator` only applies to a `Vec` field, or a `Vec` inside `Option` or `Secret`",
            ));
        }
        let default = default.map(|default| quote!(.default(#default)));
        let separator = separator.map(|separator| quote!(.separator(#separator)));
        loads.push(quote_spanned! {ty.span()=>
            #(#configuration)*
            let #local = #loader.field::<#ty>(
                #path::config::FieldSpec::new(#variable) #default #separator
            );
        });
        initializers.push(quote! {
            #(#configuration)*
            #member: #local?
        });
    }
    let construct = match &data.fields {
        Fields::Unit => quote!(Self),
        Fields::Named(_) | Fields::Unnamed(_) => quote!(Self { #(#initializers),* }),
    };
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #path::config::Section for #name #type_generics #where_clause {
            fn load(#loader: &mut #path::config::Loader<'_>) -> ::core::option::Option<Self> {
                #(#loads)*
                ::core::option::Option::Some(#construct)
            }
        }
    })
}

/// Returns whether `ty` is a `Vec`, or a `Vec` inside `Option` or `Secret`, judged by name.
fn is_list(ty: &Type) -> bool {
    let Type::Path(path) = ty else {
        return false;
    };
    let Some(last) = path.path.segments.last() else {
        return false;
    };
    if last.ident == "Vec" {
        return true;
    }
    if last.ident != "Option" && last.ident != "Secret" {
        return false;
    }
    let PathArguments::AngleBracketed(arguments) = &last.arguments else {
        return false;
    };
    matches!(arguments.args.first(), Some(GenericArgument::Type(inner)) if is_list(inner))
}

fn crate_path(attrs: &[Attribute]) -> syn::Result<syn::Path> {
    let mut options = attrs.iter().filter(|attr| attr.path().is_ident("section"));
    let Some(attr) = options.next() else {
        return Ok(parse_quote!(::kavi));
    };
    if let Some(duplicate) = options.next() {
        return Err(syn::Error::new_spanned(duplicate, "section may only be specified once"));
    }
    attributes::crate_path(attr.meta.require_list()?.tokens.clone())
}

struct FieldSpec {
    variable: LitStr,
    default: Option<LitStr>,
    separator: Option<LitStr>,
}

fn field_spec(attrs: &[Attribute], span: Span) -> syn::Result<FieldSpec> {
    let mut directives = attrs.iter().filter(|attr| attr.path().is_ident("env"));
    let Some(attr) = directives.next() else {
        return Err(syn::Error::new(
            span,
            "every section field needs `#[env(\"VARIABLE\")]` naming the environment variable it is read from",
        ));
    };
    if let Some(duplicate) = directives.next() {
        return Err(syn::Error::new_spanned(duplicate, "env may only be specified once"));
    }
    attr.parse_args_with(|input: ParseStream<'_>| {
        let variable: LitStr = input.parse()?;
        let text = variable.value();
        if text.is_empty() || text.contains(['=', '\0']) {
            return Err(syn::Error::new_spanned(
                &variable,
                "an environment variable name must be nonempty and cannot contain `=` or NUL",
            ));
        }
        let mut default = None;
        let mut separator = None;
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let key: syn::Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            let value: LitStr = input.parse()?;
            let slot = if key == "default" {
                &mut default
            } else if key == "separator" {
                if value.value().is_empty() {
                    return Err(syn::Error::new_spanned(&value, "a separator cannot be empty"));
                }
                &mut separator
            } else {
                return Err(syn::Error::new_spanned(key, "expected `default` or `separator`"));
            };
            if slot.is_some() {
                return Err(syn::Error::new_spanned(key, "this option may only be specified once"));
            }
            *slot = Some(value);
        }
        Ok(FieldSpec {
            variable,
            default,
            separator,
        })
    })
}
