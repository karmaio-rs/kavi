use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::{
    Attribute, Data, DeriveInput, Expr, Fields, GenericArgument, Index, LitStr, Member, PathArguments, Token, Type,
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
        let source = field_source(&field.attrs, field.span())?;
        let ty = &field.ty;
        let local = format_ident!("__kavi_field_{index}", span = Span::mixed_site());
        let member = field
            .ident
            .clone()
            .map_or_else(|| Member::Unnamed(Index::from(index)), Member::Named);
        let configuration = attributes::configuration(&field.attrs)?;
        let load = match source {
            FieldSource::Env {
                variable,
                fallbacks,
                default,
                separator,
            } => {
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
                quote_spanned! {ty.span()=>
                    #loader.field::<#ty>(
                        #path::config::FieldSpec::new(#variable) #(.fallback(#fallbacks))* #default #separator
                    )
                }
            }
            FieldSource::Default(Some(default)) => quote_spanned! {default.span()=>
                ::core::option::Option::<#ty>::Some(#default)
            },
            FieldSource::Default(None) => quote_spanned! {ty.span()=>
                ::core::option::Option::Some(<#ty as ::core::default::Default>::default())
            },
            FieldSource::With(function) => {
                let label = match &member {
                    Member::Named(ident) => format!("{name}.{ident}"),
                    Member::Unnamed(index) => format!("{name}.{}", index.index),
                };
                quote_spanned! {function.span()=>
                    #path::__private::config::with::<#ty>(#loader, #label, #function)
                }
            }
        };
        loads.push(quote! {
            #(#configuration)*
            let #local: ::core::option::Option<#ty> = #load;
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

/// Where one field's value comes from.
enum FieldSource {
    /// `#[env("VARIABLE", "FALLBACK", default = "..", separator = "..")]`.
    Env {
        variable: LitStr,
        fallbacks: Vec<LitStr>,
        default: Option<LitStr>,
        separator: Option<LitStr>,
    },
    /// `#[section(default = expr)]`, or `#[section(default)]` for `Default::default()`.
    Default(Option<Expr>),
    /// `#[section(with = path)]`.
    With(syn::Path),
}

fn field_source(attrs: &[Attribute], span: Span) -> syn::Result<FieldSource> {
    let mut envs = attrs.iter().filter(|attr| attr.path().is_ident("env"));
    let mut sections = attrs.iter().filter(|attr| attr.path().is_ident("section"));
    let (env, section) = (envs.next(), sections.next());
    if let Some(duplicate) = envs.next() {
        return Err(syn::Error::new_spanned(duplicate, "env may only be specified once"));
    }
    if let Some(duplicate) = sections.next() {
        return Err(syn::Error::new_spanned(duplicate, "section may only be specified once"));
    }
    match (env, section) {
        (Some(env), None) => env.parse_args_with(env_source),
        (None, Some(section)) => section_source(section),
        (Some(_), Some(section)) => Err(syn::Error::new_spanned(
            section,
            "a field is read with `#[env(..)]` or `#[section(..)]`, not both",
        )),
        (None, None) => Err(syn::Error::new(
            span,
            "every section field needs `#[env(\"VARIABLE\")]`, `#[section(default = ..)]`, or `#[section(with = ..)]`",
        )),
    }
}

fn variable_name(input: ParseStream<'_>) -> syn::Result<LitStr> {
    let variable: LitStr = input.parse()?;
    let text = variable.value();
    if text.is_empty() || text.contains(['=', '\0']) {
        return Err(syn::Error::new_spanned(
            &variable,
            "an environment variable name must be nonempty and cannot contain `=` or NUL",
        ));
    }
    Ok(variable)
}

fn env_source(input: ParseStream<'_>) -> syn::Result<FieldSource> {
    let variable = variable_name(input)?;
    let mut fallbacks = Vec::new();
    let mut default = None;
    let mut separator = None;
    while !input.is_empty() {
        input.parse::<Token![,]>()?;
        if input.is_empty() {
            break;
        }
        if input.peek(LitStr) {
            if default.is_some() || separator.is_some() {
                return Err(input.error("fallback variables come before `default` and `separator`"));
            }
            fallbacks.push(variable_name(input)?);
            continue;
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
    Ok(FieldSource::Env {
        variable,
        fallbacks,
        default,
        separator,
    })
}

fn section_source(attr: &Attribute) -> syn::Result<FieldSource> {
    let mut source = None;
    attr.parse_nested_meta(|meta| {
        if source.is_some() {
            return Err(meta.error("a field takes one of `default` or `with`"));
        }
        if meta.path.is_ident("default") {
            let default = if meta.input.peek(Token![=]) {
                Some(meta.value()?.parse::<Expr>()?)
            } else {
                None
            };
            source = Some(FieldSource::Default(default));
            Ok(())
        } else if meta.path.is_ident("with") {
            source = Some(FieldSource::With(meta.value()?.parse()?));
            Ok(())
        } else {
            Err(meta.error("expected `default`, `default = ..`, or `with = ..`"))
        }
    })?;
    source.ok_or_else(|| syn::Error::new_spanned(attr, "expected `default`, `default = ..`, or `with = ..`"))
}
