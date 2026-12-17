use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{Data, DeriveInput, Index, Member, parse::Parser, spanned::Spanned};

use crate::attributes;

pub(super) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let mut options = input.attrs.iter().filter(|attr| attr.path().is_ident("provider"));
    let path = match options.next() {
        Some(attr) => attributes::crate_path(attr.meta.require_list()?.tokens.clone())?,
        None => syn::parse_quote!(::kavi),
    };
    if let Some(duplicate) = options.next() {
        return Err(syn::Error::new_spanned(
            duplicate,
            "provider may only be specified once",
        ));
    }
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "Provider can only be derived for a struct",
        ));
    };
    let name = &input.ident;
    let mut registrations = Vec::new();
    for (index, field) in data.fields.iter().enumerate() {
        let mut skip = false;
        let mut directives = field.attrs.iter().filter(|attr| attr.path().is_ident("provider"));
        if let Some(attr) = directives.next() {
            if let Some(duplicate) = directives.next() {
                return Err(syn::Error::new_spanned(
                    duplicate,
                    "provider may only be specified once",
                ));
            }
            syn::meta::parser(|meta| {
                if !meta.path.is_ident("skip") {
                    return Err(meta.error("expected `skip`"));
                }
                if skip {
                    return Err(meta.error("skip may only be specified once"));
                }
                skip = true;
                Ok(())
            })
            .parse2(attr.meta.require_list()?.tokens.clone())?;
        }
        if skip {
            continue;
        }
        let member = field
            .ident
            .clone()
            .map_or_else(|| Member::Unnamed(Index::from(index)), Member::Named);
        let configuration = attributes::configuration(&field.attrs)?;
        registrations.push(quote_spanned! {field.ty.span()=>
            #(#configuration)*
            services.instance(::core::clone::Clone::clone(&self.#member));
        });
    }
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #path::service::Provider for #name #type_generics #where_clause {
            fn register(&self, services: &mut #path::service::Registrar<'_>) {
                #(#registrations)*
            }
        }
    })
}
