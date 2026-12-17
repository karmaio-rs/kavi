use std::path::{Path, PathBuf};

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Attribute, Data, DeriveInput, Fields, LitStr, Path as SynPath};

/// Expands `#[derive(View)]`, making a struct a view rendered from the
/// template its `#[view(..)]` attribute names.
pub(super) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let options = Options::parse(&input.attrs, &input.ident)?;
    match &input.data {
        Data::Struct(data) if matches!(data.fields, Fields::Named(_)) => {}
        _ => {
            return Err(syn::Error::new_spanned(
                &input.ident,
                "`View` needs a struct with named fields, each of which becomes a template variable",
            ));
        }
    }
    let path = options.path;
    let template = options.template;
    let name = &input.ident;
    // `view` serializes the struct. Serde's derive bounds its own impl, not the
    // struct, so a generic view states the bound here.
    let mut generics = input.generics.clone();
    generics
        .make_where_clause()
        .predicates
        .push(syn::parse_quote!(Self: #path::view::__private::Serialize));
    let (impl_generics, type_generics, where_clause) = generics.split_for_impl();
    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics #path::view::IntoView for #name #type_generics #where_clause {
            #[inline]
            fn into_view(self) -> #path::view::View {
                #path::view::__private::typed(#template, &self, ::core::any::type_name::<Self>())
            }
        }

        #[automatically_derived]
        impl #impl_generics #path::http::IntoResponse for #name #type_generics #where_clause {
            #[inline]
            fn into_response(self) -> #path::http::Response {
                #path::http::IntoResponse::into_response(#path::view::IntoView::into_view(self))
            }

            #[inline]
            fn into_outcome(self) -> ::core::result::Result<#path::http::Response, #path::Error> {
                #path::http::IntoResponse::into_outcome(#path::view::IntoView::into_view(self))
            }
        }
    })
}

struct Options {
    template: LitStr,
    path: SynPath,
}

impl Options {
    /// Reads `#[view("users.index")]` or `#[view(name = "users.index", crate = "alias")]`.
    fn parse(attrs: &[Attribute], ident: &syn::Ident) -> syn::Result<Self> {
        let mut found = attrs.iter().filter(|attr| attr.path().is_ident("view"));
        let Some(attr) = found.next() else {
            return Err(syn::Error::new_spanned(
                ident,
                "name the view's template with `#[view(\"users.index\")]`",
            ));
        };
        if let Some(extra) = found.next() {
            return Err(syn::Error::new_spanned(extra, "`#[view(..)]` may only be given once"));
        }
        let list = attr.meta.require_list()?;
        if let Ok(template) = syn::parse2::<LitStr>(list.tokens.clone()) {
            return Ok(Self {
                template,
                path: syn::parse_quote!(::kavi),
            });
        }
        let mut template = None;
        let mut path = None;
        list.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") {
                template = Some(meta.value()?.parse::<LitStr>()?);
                Ok(())
            } else if meta.path.is_ident("crate") {
                path = Some(meta.value()?.parse::<LitStr>()?.parse::<SynPath>()?);
                Ok(())
            } else {
                Err(meta.error("expected `name = \"users.index\"` or `crate = \"framework_alias\"`"))
            }
        })?;
        let template = template
            .ok_or_else(|| syn::Error::new_spanned(attr, "name the view's template with `name = \"users.index\"`"))?;
        Ok(Self {
            template,
            path: path.unwrap_or_else(|| syn::parse_quote!(::kavi)),
        })
    }
}

/// `"resources/views"`, optionally followed by `, crate = "framework_alias"`.
struct EmbedInput {
    relative: LitStr,
    path: SynPath,
}

impl syn::parse::Parse for EmbedInput {
    fn parse(input: syn::parse::ParseStream<'_>) -> syn::Result<Self> {
        let relative = input.parse::<LitStr>()?;
        let mut path = syn::parse_quote!(::kavi);
        if input.parse::<Option<syn::Token![,]>>()?.is_some() && !input.is_empty() {
            input.parse::<syn::Token![crate]>()?;
            input.parse::<syn::Token![=]>()?;
            path = input.parse::<LitStr>()?.parse::<SynPath>()?;
            input.parse::<Option<syn::Token![,]>>()?;
        }
        Ok(Self { relative, path })
    }
}

/// Expands `embed!("resources/views")` into the files under that directory,
/// relative to the calling crate's manifest, compiled into the binary.
pub(super) fn embed(input: TokenStream) -> syn::Result<TokenStream> {
    let EmbedInput { relative, path } = syn::parse2(input)?;
    let manifest = std::env::var("CARGO_MANIFEST_DIR")
        .map_err(|_| syn::Error::new(relative.span(), "`embed!` needs Cargo's `CARGO_MANIFEST_DIR`"))?;
    let root = Path::new(&manifest).join(relative.value());
    if !root.is_dir() {
        return Err(syn::Error::new(
            relative.span(),
            format!("`{}` isn't a directory", root.display()),
        ));
    }
    let mut files = Vec::new();
    collect(&root, &root, &mut files)
        .map_err(|error| syn::Error::new(relative.span(), format!("can't read `{}`: {error}", root.display())))?;
    files.sort();
    let entries = files.iter().map(|(name, path)| {
        let path = path.to_string_lossy();
        quote!((#name, ::core::include_bytes!(#path) as &'static [u8]))
    });
    let root = root.to_string_lossy();
    Ok(quote! {
        #path::support::Embedded::__new(#root, &[#(#entries),*])
    })
}

/// Collects every file under `dir` that isn't hidden, named by its path from
/// `root` with forward slashes.
fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, PathBuf)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if entry.file_type()?.is_dir() {
            collect(root, &path, files)?;
        } else {
            let name = path
                .strip_prefix(root)
                .expect("walked from the root")
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            files.push((name, path));
        }
    }
    Ok(())
}
