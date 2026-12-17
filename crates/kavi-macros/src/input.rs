//! `#[derive(Input)]` and `#[derive(InputField)]`.
//!
//! An input struct decodes into a generated partial: one never-failing
//! partial value per field, filled by a generated `Fields` implementation that
//! matches the input's keys against the fields' wire names. Finishing the
//! partial converts each field, applies defaults, runs the `#[validate(..)]`
//! rules, and builds the struct only when nothing failed.

use std::collections::BTreeMap;

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::{
    Attribute, Data, DeriveInput, Expr, ExprPath, Fields, GenericParam, Ident, LitStr, Meta, Token, Type, parse_quote,
    punctuated::Punctuated, spanned::Spanned, visit_mut::VisitMut,
};

use crate::attributes;

/// Implements `Decode`, `Deserialize`, and `Input` for a struct with named fields.
pub(super) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let container = Container::parse(&input)?;
    let path = &container.path;
    let name = &input.ident;
    let Data::Struct(data) = &input.data else {
        return Err(syn::Error::new_spanned(
            name,
            "Input requires a struct with named fields",
        ));
    };
    let Fields::Named(named) = &data.fields else {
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

    let mut fields = Vec::new();
    for field in &named.named {
        fields.push(Field::parse(field, &container)?);
    }
    let names: BTreeMap<String, usize> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| (field.ident.to_string().trim_start_matches("r#").to_owned(), index))
        .collect();
    for field in &mut fields {
        let rules = std::mem::take(&mut field.raw_rules);
        field.rules = rules
            .into_iter()
            .map(|rule| Rule::parse(rule, field, &names))
            .collect::<syn::Result<_>>()?;
    }
    check_confirmed_transforms(&fields, &names)?;
    let labels: Vec<String> = fields.iter().map(Field::label_text).collect();

    let d = quote!(#path::http::input::decode);
    let dp = quote!(#path::__private::decode);
    let v = quote!(#path::validation);
    let fields_ty = format_ident!("__KaviFields{}", name, span = Span::mixed_site());

    // The partial struct and the key matcher.
    let mut declarations = Vec::new();
    let mut arms = Vec::new();
    let mut readers = Vec::new();
    for field in &fields {
        let cfg = &field.cfg;
        let ident = &field.ident;
        if field.skipped {
            continue;
        }
        let partial = field.partial_type(&d, &quote!(#path::__private::serde), &mut readers);
        declarations.push(quote!(#(#cfg)* #ident: #partial));
        let keys = std::iter::once(&field.wire).chain(&field.aliases);
        arms.push(quote! {
            #(#cfg)*
            #(#keys)|* => { self.#ident = #dp::next_value(map)?; }
        });
    }
    let unknown_decl = container
        .deny_unknown
        .then(|| quote!(__kavi_unknown: ::std::vec::Vec<::std::string::String>,));
    let unknown_arm = if container.deny_unknown {
        quote!(_ => { #dp::skip_value(map)?; self.__kavi_unknown.push(key); })
    } else {
        quote!(_ => { #dp::skip_value(map)?; })
    };
    let unknown_report = container.deny_unknown.then(|| {
        quote! {
            for key in &__kavi_fields.__kavi_unknown {
                __kavi_failed = true;
                #dp::unknown_field(__kavi_field, key);
            }
        }
    });

    // Container defaults.
    let container_default = container.default.as_ref().map(|default| {
        let source = match default {
            ContainerDefault::Trait => quote!(<#name as ::core::default::Default>::default()),
            ContainerDefault::Path(function) => quote!(#function()),
        };
        let bindings = fields.iter().map(|field| {
            let cfg = &field.cfg;
            let ident = &field.ident;
            let binding = field.default_binding();
            quote!(#(#cfg)* #ident: #binding)
        });
        quote!(let #name { #(#bindings),* } = #source;)
    });

    // Finishing each field.
    let mut finishes = Vec::new();
    for field in &fields {
        finishes.push(field.finish_code(&d, &v, &container));
    }
    // Each field's errors, from decoding and then from its rules, in field order.
    let merges = fields.iter().filter(|field| !field.skipped).map(|field| {
        let cfg = &field.cfg;
        let ident = &field.ident;
        let wire = &field.wire;
        let buffer = field.buffer();
        let fallback = container.lenient.then(|| {
            let fallback = field.fallback(&container);
            quote! {
                if let ::core::option::Option::Some(__kavi_fallback) = #fallback {
                    #ident = ::core::option::Option::Some(__kavi_fallback);
                    #buffer = #dp::InvalidInput::new();
                }
            }
        });
        quote! {
            #(#cfg)*
            {
                #buffer.extend(__kavi_rule_errors.take_under(&#dp::join(__kavi_field.path(), #wire)));
                if !#buffer.is_empty() {
                    #fallback
                    __kavi_failed |= !#buffer.is_empty();
                    __kavi_field.extend(#buffer);
                }
            }
        }
    });
    let refs_ty = format_ident!("__KaviRefs{}", name, span = Span::mixed_site());
    let ref_fields: Vec<_> = fields
        .iter()
        .map(|field| {
            let cfg = &field.cfg;
            let ident = &field.ident;
            let ty = &field.ty;
            quote!(#(#cfg)* #ident: ::core::option::Option<&'kavi #ty>)
        })
        .collect();
    let ref_names: Vec<_> = fields
        .iter()
        .map(|field| {
            let cfg = &field.cfg;
            let ident = &field.ident;
            quote!(#(#cfg)* #ident)
        })
        .collect();
    let finish_refs = fields.iter().map(|field| {
        let cfg = &field.cfg;
        let ident = &field.ident;
        quote!(#(#cfg)* #ident: #ident.as_ref())
    });
    let self_refs = fields.iter().map(|field| {
        let cfg = &field.cfg;
        let ident = &field.ident;
        quote!(#(#cfg)* #ident: ::core::option::Option::Some(&self.#ident))
    });
    let unwraps = fields.iter().map(|field| {
        let cfg = &field.cfg;
        let ident = &field.ident;
        quote!(#(#cfg)* #ident: #ident?)
    });

    // Rules.
    let rule_blocks = fields
        .iter()
        .zip(&labels)
        .map(|(field, _)| field.rules_code(&v, &d, &fields, &labels, path));

    // Revalidation and hooks.
    let revalidates = fields.iter().filter(|field| field.decodes()).map(|field| {
        let cfg = &field.cfg;
        let ident = &field.ident;
        let wire = &field.wire;
        let label = field.label_tokens();
        let invalid = field.invalid_tokens();
        quote! {
            #(#cfg)*
            #d::Decode::revalidate(&self.#ident, &mut __kavi_field.field(#wire, #label, #invalid));
        }
    });
    let check_types: Vec<_> = fields
        .iter()
        .filter(|field| field.decodes())
        .map(|field| {
            let ty = &field.ty;
            quote!(<#ty as #d::Decode>::CHECKS)
        })
        .collect();
    let has_check = container.check.is_some();
    let nested_checks = fields.iter().filter(|field| field.decodes()).map(|field| {
        let cfg = &field.cfg;
        let ident = &field.ident;
        let ty = &field.ty;
        let wire = &field.wire;
        quote! {
            #(#cfg)*
            if <#ty as #d::Decode>::CHECKS {
                #d::Decode::check(&self.#ident, request, &#dp::join(path, #wire)).await?;
            }
        }
    });
    let own_check = container.check.as_ref().map(|check| {
        quote! {
            #dp::nest(
                (#check)(self, request).await.map_err(::core::convert::Into::<#path::Error>::into),
                path,
            )?;
        }
    });
    let form = match &container.form {
        Some(form) => quote!(::core::option::Option::Some(#form)),
        None => quote!(::core::option::Option::None),
    };

    let readers = readers.iter();
    Ok(quote! {
        const _: () = {
            #(#readers)*

            #[doc(hidden)]
            #[derive(::core::default::Default)]
            pub struct #fields_ty {
                #(#declarations,)*
                #unknown_decl
            }

            impl #d::Fields for #fields_ty {
                fn field<'de, A: #path::__private::serde::de::MapAccess<'de>>(
                    &mut self,
                    key: ::std::string::String,
                    map: &mut A,
                ) -> ::core::result::Result<(), A::Error> {
                    match key.as_str() {
                        #(#arms)*
                        #unknown_arm
                    }
                    ::core::result::Result::Ok(())
                }
            }

            #[doc(hidden)]
            pub struct #refs_ty<'kavi> {
                #(#ref_fields,)*
            }

            impl #name {
                #[doc(hidden)]
                #[allow(unused_variables, unused_mut, clippy::all)]
                fn __kavi_rules(__kavi_field: &mut #d::Finish<'_>, __kavi_refs: #refs_ty<'_>) {
                    let #refs_ty { #(#ref_names,)* } = __kavi_refs;
                    #(#rule_blocks)*
                }
            }

            #[automatically_derived]
            impl #d::Decode for #name {
                type Partial = #d::StructPartial<#fields_ty>;

                const CHECKS: bool = #has_check #(|| #check_types)*;

                #[allow(unused_mut, clippy::all)]
                fn finish(__kavi_partial: Self::Partial, __kavi_field: &mut #d::Finish<'_>) -> ::core::option::Option<Self> {
                    let __kavi_fields = __kavi_partial.fields(__kavi_field)?;
                    let mut __kavi_failed = false;
                    #container_default
                    #(#finishes)*
                    let mut __kavi_rule_errors = #path::http::input::InvalidInput::new();
                    {
                        let mut __kavi_rules_slot = __kavi_field.detached(&mut __kavi_rule_errors);
                        Self::__kavi_rules(&mut __kavi_rules_slot, #refs_ty { #(#finish_refs,)* });
                    }
                    #(#merges)*
                    __kavi_failed |= !__kavi_rule_errors.is_empty();
                    __kavi_field.extend(__kavi_rule_errors);
                    #unknown_report
                    if __kavi_failed {
                        return ::core::option::Option::None;
                    }
                    ::core::option::Option::Some(Self { #(#unwraps,)* })
                }

                fn revalidate(&self, __kavi_field: &mut #d::Finish<'_>) {
                    #(#revalidates)*
                    Self::__kavi_rules(__kavi_field, #refs_ty { #(#self_refs,)* });
                }

                fn check<'a>(
                    &'a self,
                    request: &'a #path::http::Request,
                    path: &'a str,
                ) -> #d::CheckFuture<'a> {
                    ::std::boxed::Box::pin(async move {
                        #(#nested_checks)*
                        #own_check
                        ::core::result::Result::Ok(())
                    })
                }
            }

            #[automatically_derived]
            impl<'de> #path::__private::serde::Deserialize<'de> for #name {
                fn deserialize<D>(deserializer: D) -> ::core::result::Result<Self, D::Error>
                where
                    D: #path::__private::serde::Deserializer<'de>,
                {
                    let partial = <#d::StructPartial<#fields_ty> as #path::__private::serde::Deserialize<'de>>::deserialize(deserializer)?;
                    #dp::finish_root::<Self>(partial)
                        .map_err(<D::Error as #path::__private::serde::de::Error>::custom)
                }
            }

            #[automatically_derived]
            impl #path::http::input::Input for #name {
                const FORM: ::core::option::Option<&'static str> = #form;
            }
        };
    })
}

/// Implements `Decode` and `Checked` for an enum or a one-field struct.
pub(super) fn expand_field(input: DeriveInput) -> syn::Result<TokenStream> {
    let path = crate_path(&input.attrs)?;
    let name = &input.ident;
    if let Some(param) = input.generics.params.first() {
        return Err(syn::Error::new_spanned(param, "InputField types can't be generic"));
    }
    let d = quote!(#path::http::input::decode);
    let v = quote!(#path::validation);
    let checked = match &input.data {
        Data::Enum(_) => quote! {
            impl #v::Checked for #name {
                type Value = Self;

                #[inline]
                fn value(&self) -> ::core::option::Option<&Self> {
                    ::core::option::Option::Some(self)
                }
            }
        },
        Data::Struct(data) if data.fields.len() == 1 => {
            let field = data.fields.iter().next().expect("one field");
            let ty = &field.ty;
            let member = match &field.ident {
                Some(ident) => quote!(#ident),
                None => quote!(0),
            };
            quote! {
                impl #v::Checked for #name {
                    type Value = <#ty as #v::Checked>::Value;

                    #[inline]
                    fn value(&self) -> ::core::option::Option<&Self::Value> {
                        #v::Checked::value(&self.#member)
                    }

                    #[inline]
                    fn presence(&self) -> #v::Presence {
                        #v::Checked::presence(&self.#member)
                    }
                }
            }
        }
        _ => {
            return Err(syn::Error::new_spanned(
                name,
                "InputField requires an enum or a struct with one field",
            ));
        }
    };
    Ok(quote! {
        const _: () = {
            #[automatically_derived]
            impl #d::Decode for #name {
                type Partial = #d::Captured<Self>;

                #[inline]
                fn finish(partial: Self::Partial, field: &mut #d::Finish<'_>) -> ::core::option::Option<Self> {
                    partial.finish(field)
                }
            }

            #[automatically_derived]
            #checked

            #[automatically_derived]
            impl #v::transforms::Transformable for #name {
                type Value = Self;

                #[inline]
                fn transform_with<X: #v::transforms::Transform<Self> + ?::core::marker::Sized>(&mut self, transform: &X) {
                    transform.transform(self);
                }
            }
        };
    })
}

/// The struct's options: its own `#[input(..)]` and the `#[serde(..)]` options Input reads.
struct Container {
    path: syn::Path,
    check: Option<Expr>,
    form: Option<LitStr>,
    lenient: bool,
    rename_all: Option<Case>,
    deny_unknown: bool,
    default: Option<ContainerDefault>,
}

/// How the struct fills fields its input leaves out, from a container-level `#[serde(default)]`.
enum ContainerDefault {
    Trait,
    Path(ExprPath),
}

impl Container {
    fn parse(input: &DeriveInput) -> syn::Result<Self> {
        let mut container = Self {
            path: parse_quote!(::kavi),
            check: None,
            form: None,
            lenient: false,
            rename_all: None,
            deny_unknown: false,
            default: None,
        };
        for attr in &input.attrs {
            if attr.path().is_ident("transform") {
                return Err(syn::Error::new_spanned(
                    attr,
                    "`#[transform(..)]` goes on the struct's fields, not the struct",
                ));
            } else if attr.path().is_ident("input") {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("crate") {
                        let value: LitStr = meta.value()?.parse()?;
                        container.path = value.parse()?;
                    } else if meta.path.is_ident("check") {
                        container.check = Some(meta.value()?.parse()?);
                    } else if meta.path.is_ident("form") {
                        container.form = Some(meta.value()?.parse()?);
                    } else if meta.path.is_ident("lenient") {
                        container.lenient = true;
                    } else {
                        return Err(meta.error("expected `crate`, `check`, `form`, or `lenient`"));
                    }
                    Ok(())
                })?;
            } else if attr.path().is_ident("serde") {
                for meta in serde_metas(attr)? {
                    let key = meta.path();
                    if key.is_ident("rename_all") {
                        if let Some(case) = deserialize_value(&meta)? {
                            container.rename_all = Some(Case::parse(&case)?);
                        }
                    } else if key.is_ident("deny_unknown_fields") {
                        container.deny_unknown = true;
                    } else if key.is_ident("default") {
                        container.default = Some(match &meta {
                            Meta::Path(_) => ContainerDefault::Trait,
                            Meta::NameValue(value) => ContainerDefault::Path(string_path(&value.value)?),
                            Meta::List(_) => {
                                return Err(syn::Error::new_spanned(
                                    &meta,
                                    "expected `default` or `default = \"path\"`",
                                ));
                            }
                        });
                    } else if ["rename", "bound", "expecting", "crate", "into"]
                        .iter()
                        .any(|name| key.is_ident(name))
                    {
                        // Naming the struct itself, or serializing only.
                    } else if ["from", "try_from", "remote"].iter().any(|name| key.is_ident(name)) {
                        return Err(syn::Error::new_spanned(
                            &meta,
                            "Input reads the struct's own fields; derive `Deserialize` directly to convert from another type",
                        ));
                    } else {
                        return Err(syn::Error::new_spanned(
                            &meta,
                            "Input doesn't support this serde option",
                        ));
                    }
                }
            }
        }
        Ok(container)
    }
}

/// One field of the struct.
struct Field {
    ident: Ident,
    ty: Type,
    cfg: Vec<Attribute>,
    wire: LitStr,
    aliases: Vec<LitStr>,
    default: Option<FieldDefault>,
    skipped: bool,
    leaf: bool,
    with: Option<syn::Path>,
    label: Option<LitStr>,
    invalid: Option<LitStr>,
    bail: bool,
    raw_rules: Vec<Expr>,
    rules: Vec<Rule>,
    transforms: Vec<Expr>,
}

enum FieldDefault {
    Trait,
    Path(ExprPath),
}

impl Field {
    fn parse(field: &syn::Field, container: &Container) -> syn::Result<Self> {
        let ident = field.ident.clone().expect("named field");
        let rust_name = ident.to_string().trim_start_matches("r#").to_owned();
        let mut parsed = Self {
            wire: LitStr::new(
                &container
                    .rename_all
                    .map_or_else(|| rust_name.clone(), |case| case.apply(&rust_name)),
                ident.span(),
            ),
            ident,
            ty: field.ty.clone(),
            cfg: attributes::configuration(&field.attrs)?,
            aliases: Vec::new(),
            default: None,
            skipped: false,
            leaf: false,
            with: None,
            label: None,
            invalid: None,
            bail: false,
            raw_rules: Vec::new(),
            rules: Vec::new(),
            transforms: Vec::new(),
        };
        for attr in &field.attrs {
            if attr.path().is_ident("serde") {
                for meta in serde_metas(attr)? {
                    parsed.serde_option(&meta)?;
                }
            } else if attr.path().is_ident("input") {
                attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("leaf") {
                        parsed.leaf = true;
                        Ok(())
                    } else {
                        Err(meta.error("expected `leaf`"))
                    }
                })?;
            } else if attr.path().is_ident("validate") {
                let items = attr.parse_args_with(Punctuated::<Expr, Token![,]>::parse_terminated)?;
                for item in items {
                    parsed.validate_item(item)?;
                }
            } else if attr.path().is_ident("transform") {
                let items = attr.parse_args_with(Punctuated::<Expr, Token![,]>::parse_terminated)?;
                if items.is_empty() {
                    return Err(syn::Error::new_spanned(attr, "expected at least one transform"));
                }
                parsed.transforms.extend(items);
            }
        }
        if parsed.skipped && !parsed.transforms.is_empty() {
            return Err(syn::Error::new_spanned(
                &parsed.ident,
                "a field that isn't read from the input can't have transforms",
            ));
        }
        if parsed.skipped && !parsed.raw_rules.is_empty() {
            return Err(syn::Error::new_spanned(
                &parsed.ident,
                "a field that isn't read from the input can't have rules",
            ));
        }
        Ok(parsed)
    }

    fn serde_option(&mut self, meta: &Meta) -> syn::Result<()> {
        let key = meta.path();
        if key.is_ident("rename") {
            if let Some(name) = deserialize_value(meta)? {
                self.wire = LitStr::new(&name, meta.span());
            }
        } else if key.is_ident("alias") {
            self.aliases.push(string_value(meta)?);
        } else if key.is_ident("default") {
            self.default = Some(match meta {
                Meta::Path(_) => FieldDefault::Trait,
                Meta::NameValue(value) => FieldDefault::Path(string_path(&value.value)?),
                Meta::List(_) => {
                    return Err(syn::Error::new_spanned(
                        meta,
                        "expected `default` or `default = \"path\"`",
                    ));
                }
            });
        } else if key.is_ident("skip") || key.is_ident("skip_deserializing") {
            self.skipped = true;
        } else if key.is_ident("deserialize_with") {
            self.with = Some(string_path(&string_expr(meta)?)?.path);
        } else if key.is_ident("with") {
            let mut path = string_path(&string_expr(meta)?)?.path;
            path.segments.push(parse_quote!(deserialize));
            self.with = Some(path);
        } else if ["skip_serializing", "skip_serializing_if", "serialize_with", "getter"]
            .iter()
            .any(|name| key.is_ident(name))
        {
            // Serializing only.
        } else if key.is_ident("flatten") {
            return Err(syn::Error::new_spanned(
                meta,
                "Input doesn't support `flatten`: declare the nested struct as a field instead",
            ));
        } else {
            return Err(syn::Error::new_spanned(meta, "Input doesn't support this serde option"));
        }
        Ok(())
    }

    fn validate_item(&mut self, item: Expr) -> syn::Result<()> {
        if let Expr::Assign(assign) = &item
            && let Expr::Path(left) = &*assign.left
        {
            let value = || -> syn::Result<LitStr> {
                match &*assign.right {
                    Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(value),
                        ..
                    }) => Ok(value.clone()),
                    other => Err(syn::Error::new_spanned(other, "expected a string literal")),
                }
            };
            if left.path.is_ident("label") {
                self.label = Some(value()?);
                return Ok(());
            }
            if left.path.is_ident("invalid") {
                self.invalid = Some(value()?);
                return Ok(());
            }
            return Err(syn::Error::new_spanned(left, "expected `label` or `invalid`"));
        }
        if let Expr::Path(path) = &item
            && path.path.is_ident("bail")
        {
            self.bail = true;
            return Ok(());
        }
        self.raw_rules.push(item);
        Ok(())
    }

    /// Whether the field has a `Decode` type the struct decodes.
    fn decodes(&self) -> bool {
        !self.skipped && !self.leaf && self.with.is_none()
    }

    fn label_text(&self) -> String {
        self.label
            .as_ref()
            .map_or_else(|| self.wire.value().replace('_', " "), LitStr::value)
    }

    fn label_tokens(&self) -> TokenStream {
        match &self.label {
            Some(label) => quote!(::core::option::Option::Some(#label)),
            None => quote!(::core::option::Option::None),
        }
    }

    fn invalid_tokens(&self) -> TokenStream {
        match &self.invalid {
            Some(invalid) => quote!(::core::option::Option::Some(#invalid)),
            None => quote!(::core::option::Option::None),
        }
    }

    fn partial_type(&self, d: &TokenStream, serde: &TokenStream, readers: &mut Vec<TokenStream>) -> TokenStream {
        let ty = &self.ty;
        if let Some(with) = &self.with {
            let reader = format_ident!(
                "__KaviRead_{}",
                self.ident.to_string().trim_start_matches("r#"),
                span = Span::mixed_site()
            );
            readers.push(quote! {
                #[doc(hidden)]
                pub struct #reader;

                impl #d::Read<#ty> for #reader {
                    fn read<'de, D: #serde::Deserializer<'de>>(deserializer: D) -> ::core::result::Result<#ty, D::Error> {
                        #with(deserializer)
                    }
                }
            });
            return quote!(#d::Captured<#ty, #reader>);
        }
        if self.leaf {
            return quote!(#d::Captured<#ty>);
        }
        quote!(<#ty as #d::Decode>::Partial)
    }

    fn default_binding(&self) -> Ident {
        format_ident!(
            "__kavi_default_{}",
            self.ident.to_string().trim_start_matches("r#"),
            span = Span::mixed_site()
        )
    }

    /// The value the field takes when the input leaves it out, if it has one.
    fn default_value(&self, container: &Container) -> Option<TokenStream> {
        match &self.default {
            Some(FieldDefault::Trait) => Some(quote!(::core::default::Default::default())),
            Some(FieldDefault::Path(path)) => Some(quote!(#path())),
            None if container.default.is_some() => {
                let binding = self.default_binding();
                Some(quote!(#binding))
            }
            None => None,
        }
    }

    /// The value a lenient field falls back to when its value fails: its
    /// default, or what the field is when the input leaves it out.
    fn fallback(&self, container: &Container) -> TokenStream {
        let path = &container.path;
        let dp = quote!(#path::__private::decode);
        let ty = &self.ty;
        match self.default_value(container) {
            Some(default) => quote!(::core::option::Option::Some(#default)),
            None if self.decodes() => quote!(#dp::fallback::<#ty>()),
            None => quote!(::core::option::Option::None),
        }
    }

    /// The buffer a field's errors collect in, so they're reported in field order.
    fn buffer(&self) -> Ident {
        format_ident!(
            "__kavi_errors_{}",
            self.ident.to_string().trim_start_matches("r#"),
            span = Span::mixed_site()
        )
    }

    fn finish_code(&self, d: &TokenStream, v: &TokenStream, container: &Container) -> TokenStream {
        let path = &container.path;
        let dp = quote!(#path::__private::decode);
        let cfg = &self.cfg;
        let ident = &self.ident;
        let ty = &self.ty;
        if self.skipped {
            let value = self
                .default_value(container)
                .unwrap_or_else(|| quote!(::core::default::Default::default()));
            return quote! {
                #(#cfg)*
                let mut #ident: ::core::option::Option<#ty> = ::core::option::Option::Some(#value);
            };
        }
        let wire = &self.wire;
        let label = self.label_tokens();
        let invalid = self.invalid_tokens();
        let buffer = self.buffer();
        let finish = if self.decodes() {
            quote!(<#ty as #d::Decode>::finish(__kavi_partial, &mut __kavi_slot))
        } else {
            quote!(__kavi_partial.finish_any(&mut __kavi_slot))
        };
        let transformed = if self.transforms.is_empty() {
            finish
        } else {
            let transforms = self.transforms.iter().map(|transform| {
                let span = transform.span();
                let transform = transform_tokens(v, transform);
                quote_spanned! {span=>
                    #v::transforms::apply(__kavi_value, &#transform);
                }
            });
            quote! {{
                let mut __kavi_value = #finish;
                if let ::core::option::Option::Some(__kavi_value) = &mut __kavi_value {
                    #(#transforms)*
                }
                __kavi_value
            }}
        };
        let missing = self.default_value(container).map(|default| {
            quote! {
                if #d::Partial::is_missing(&__kavi_partial) {
                    ::core::option::Option::Some(#default)
                } else
            }
        });
        quote! {
            #(#cfg)*
            let mut #buffer = #dp::InvalidInput::new();
            #(#cfg)*
            let mut #ident: ::core::option::Option<#ty> = {
                let __kavi_partial = __kavi_fields.#ident;
                #missing {
                    let mut __kavi_slot = __kavi_field.field_into(&mut #buffer, #wire, #label, #invalid);
                    #transformed
                }
            };
        }
    }

    fn rules_code(
        &self,
        v: &TokenStream,
        d: &TokenStream,
        fields: &[Field],
        labels: &[String],
        path: &syn::Path,
    ) -> TokenStream {
        if self.rules.is_empty() {
            return TokenStream::new();
        }
        let cfg = &self.cfg;
        let ident = &self.ident;
        let wire = &self.wire;
        let label = self.label_tokens();
        let invalid = self.invalid_tokens();
        let bail = self.bail;
        let rules = self
            .rules
            .iter()
            .map(|rule| rule.code(v, fields, labels, path, bail, quote!(__kavi_value), quote!(__kavi_slot)));
        let _ = d;
        quote! {
            #(#cfg)*
            if let ::core::option::Option::Some(__kavi_value) = #ident {
                let mut __kavi_slot = __kavi_field.field(#wire, #label, #invalid);
                let mut __kavi_stop = #v::Checked::presence(__kavi_value) == #v::Presence::Skipped;
                #(#rules)*
            }
        }
    }
}

/// The built-in transforms, written by name in `#[transform(..)]`.
const TRANSFORMS: &[&str] = &["lowercase", "uppercase", "trim", "squish"];

/// The expression for one transform: a built-in by name, or the expression as written.
fn transform_tokens(v: &TokenStream, transform: &Expr) -> TokenStream {
    if let Expr::Path(path) = transform
        && let Some(name) = path.path.get_ident()
        && TRANSFORMS.contains(&name.to_string().as_str())
    {
        let v = respan(v.clone(), name.span());
        return quote_spanned!(name.span()=> #v::transforms::#name());
    }
    quote!(#transform)
}

/// Gives every token of `tokens` the span `span`, so errors point at what the user wrote.
fn respan(tokens: TokenStream, span: Span) -> TokenStream {
    tokens
        .into_iter()
        .map(|mut token| {
            token.set_span(span);
            token
        })
        .collect()
}

/// Requires a `confirmed` field with transforms and its `_confirmation`
/// field to declare the same ones, so both are compared after the same changes.
fn check_confirmed_transforms(fields: &[Field], names: &BTreeMap<String, usize>) -> syn::Result<()> {
    let spelled = |field: &Field| -> Vec<String> {
        field
            .transforms
            .iter()
            .map(|transform| quote!(#transform).to_string())
            .collect()
    };
    for field in fields {
        let confirmed = field.rules.iter().any(|rule| {
            matches!(&rule.kind, RuleKind::Cross(name, other)
                if name == "confirmed" && other.to_string().ends_with("_confirmation"))
        });
        if !confirmed {
            continue;
        }
        let other_name = format!("{}_confirmation", field.ident.to_string().trim_start_matches("r#"));
        let Some(&index) = names.get(&other_name) else {
            continue;
        };
        let other = &fields[index];
        if spelled(field) != spelled(other) {
            let wanted = if field.transforms.is_empty() {
                format!(
                    "remove the transforms from `{other_name}`, or add them to `{}` too",
                    field.ident
                )
            } else {
                let list = field
                    .transforms
                    .iter()
                    .map(|transform| quote!(#transform).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("add `#[transform({list})]` to `{other_name}`, so both are compared after the same changes")
            };
            return Err(syn::Error::new_spanned(
                &other.ident,
                format!("`{}` is `confirmed` with different transforms: {wanted}", field.ident),
            ));
        }
    }
    Ok(())
}

/// One rule from `#[validate(..)]`.
struct Rule {
    kind: RuleKind,
    message: Option<Expr>,
    span: Span,
}

enum RuleKind {
    /// A rule checked against the field's value: built in, or any expression implementing `Rule`.
    Value(TokenStream),
    /// `filled`, `accepted`, `declined`, `prohibited`: checks of the field's presence.
    Presence(Ident),
    /// `required_if(..)`, `prohibited_if(..)`, `accepted_if(..)`: presence under a condition.
    Conditional(Ident, Expr, Vec<Ident>),
    /// A comparison with another field: `same`, `after`, `gt`, and the rest.
    Cross(Ident, Ident),
    /// Rules for every item of a list or map.
    Each(Vec<Rule>),
}

/// Built-in rules that take no arguments.
const BARE: &[&str] = &[
    "email",
    "url",
    "alpha",
    "alpha_num",
    "alpha_dash",
    "ascii",
    "lowercase",
    "uppercase",
    "distinct",
    "image",
    "timezone",
    "uuid",
    "ulid",
    "json",
    "mac_address",
    "hex_color",
    "ip",
    "ipv4",
    "ipv6",
    "after_today",
    "today_or_after",
    "before_today",
    "today_or_before",
];

/// Built-in rules that take arguments as written.
const CALLED: &[&str] = &[
    "min_length",
    "max_length",
    "length",
    "min",
    "max",
    "between",
    "multiple_of",
    "min_items",
    "max_items",
    "digits",
    "date_format",
    "min_kilobytes",
    "max_kilobytes",
];

/// Built-in rules whose arguments are a list of values.
const LISTED: &[&str] = &[
    "one_of",
    "not_one_of",
    "starts_with",
    "ends_with",
    "contains",
    "doesnt_contain",
    "mimes",
    "extensions",
];

const PRESENCE: &[&str] = &["filled", "accepted", "declined", "prohibited"];
const CONDITIONAL: &[&str] = &["required_if", "prohibited_if", "accepted_if"];
const CROSS: &[&str] = &[
    "same",
    "different",
    "gt",
    "gte",
    "lt",
    "lte",
    "after",
    "after_or_equal",
    "before",
    "before_or_equal",
];

impl Rule {
    fn parse(expr: Expr, field: &Field, names: &BTreeMap<String, usize>) -> syn::Result<Self> {
        let span = expr.span();
        let (base, message) = match expr {
            Expr::MethodCall(call) if call.method == "message" && call.args.len() == 1 => {
                (*call.receiver, call.args.into_iter().next())
            }
            other => (other, None),
        };
        let kind = Self::kind(base, field, names)?;
        Ok(Self { kind, message, span })
    }

    fn kind(base: Expr, field: &Field, names: &BTreeMap<String, usize>) -> syn::Result<RuleKind> {
        let (name, args) = match &base {
            Expr::Path(path) if path.path.get_ident().is_some() => (path.path.get_ident().cloned(), None),
            Expr::Call(call) => match &*call.func {
                Expr::Path(path) if path.path.get_ident().is_some() => {
                    (path.path.get_ident().cloned(), Some(call.args.clone()))
                }
                _ => (None, None),
            },
            _ => (None, None),
        };
        let Some(name) = name else {
            return Ok(RuleKind::Value(quote!(#base)));
        };
        let text = name.to_string();
        let rules = quote_spanned!(name.span()=> rules);
        let field_ident = |expr: &Expr| -> syn::Result<Ident> {
            match expr {
                Expr::Path(path) if path.path.get_ident().is_some() => {
                    let ident = path.path.get_ident().cloned().expect("ident");
                    if names.contains_key(ident.to_string().trim_start_matches("r#")) {
                        Ok(ident)
                    } else {
                        Err(syn::Error::new_spanned(
                            expr,
                            format!("the struct has no field named `{ident}`"),
                        ))
                    }
                }
                other => Err(syn::Error::new_spanned(other, "expected the name of another field")),
            }
        };
        match (text.as_str(), &args) {
            ("each", Some(args)) => {
                let rules = args
                    .iter()
                    .cloned()
                    .map(|rule| Rule::parse(rule, field, names))
                    .collect::<syn::Result<Vec<_>>>()?;
                if let Some(rule) = rules.iter().find(|rule| !matches!(rule.kind, RuleKind::Value(_))) {
                    return Err(syn::Error::new(rule.span, "`each` takes rules for the items' values"));
                }
                Ok(RuleKind::Each(rules))
            }
            (name_text, None) if BARE.contains(&name_text) => Ok(RuleKind::Value(quote!(#rules::#name()))),
            ("url", Some(args)) => {
                let args = args.iter();
                Ok(RuleKind::Value(quote!(#rules::url_schemes([#(#args),*]))))
            }
            (name_text, Some(args)) if CALLED.contains(&name_text) => {
                let args = args.iter();
                Ok(RuleKind::Value(quote!(#rules::#name(#(#args),*))))
            }
            (name_text, Some(args)) if LISTED.contains(&name_text) => {
                let args = args.iter();
                Ok(RuleKind::Value(quote!(#rules::#name([#(#args),*]))))
            }
            ("regex" | "not_regex", Some(args)) if args.len() == 1 => {
                let Some(Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(pattern),
                    ..
                })) = args.first()
                else {
                    return Err(syn::Error::new_spanned(args, "expected a pattern in a string literal"));
                };
                if let Err(error) = regex_syntax::parse(&pattern.value()) {
                    return Err(syn::Error::new_spanned(pattern, format!("invalid pattern: {error}")));
                }
                Ok(RuleKind::Value(quote! {{
                    static PATTERN: ::std::sync::LazyLock<KaviRegex> =
                        ::std::sync::LazyLock::new(|| KaviRegex::new(#pattern).expect("checked when compiled"));
                    #rules::#name(&PATTERN)
                }}))
            }
            (name_text, None) if PRESENCE.contains(&name_text) => Ok(RuleKind::Presence(name)),
            (name_text, Some(args)) if CONDITIONAL.contains(&name_text) && args.len() == 1 => {
                let mut condition = args.first().cloned().expect("one argument");
                let mut collect = FieldRefs {
                    names,
                    found: Vec::new(),
                };
                collect.visit_expr_mut(&mut condition);
                Ok(RuleKind::Conditional(name, condition, collect.found))
            }
            ("confirmed", None) => {
                let other = format!("{}_confirmation", field.ident.to_string().trim_start_matches("r#"));
                if !names.contains_key(&other) {
                    return Err(syn::Error::new_spanned(
                        &name,
                        format!("`confirmed` compares with a `{other}` field, which the struct doesn't declare"),
                    ));
                }
                Ok(RuleKind::Cross(
                    Ident::new("confirmed", name.span()),
                    Ident::new(&other, field.ident.span()),
                ))
            }
            (name_text, Some(args)) if CROSS.contains(&name_text) && args.len() == 1 => {
                Ok(RuleKind::Cross(name, field_ident(args.first().expect("one argument"))?))
            }
            (name_text, _)
                if BARE.contains(&name_text)
                    || CALLED.contains(&name_text)
                    || LISTED.contains(&name_text)
                    || PRESENCE.contains(&name_text)
                    || CONDITIONAL.contains(&name_text)
                    || CROSS.contains(&name_text)
                    || name_text == "each"
                    || name_text == "confirmed" =>
            {
                Err(syn::Error::new_spanned(
                    &base,
                    format!("`{name_text}` takes different arguments"),
                ))
            }
            _ => Ok(RuleKind::Value(quote!(#base))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn code(
        &self,
        v: &TokenStream,
        fields: &[Field],
        labels: &[String],
        path: &syn::Path,
        bail: bool,
        value: TokenStream,
        slot: TokenStream,
    ) -> TokenStream {
        let message = match &self.message {
            Some(message) => quote!(let __kavi_message = __kavi_message.retemplate(#message);),
            None => TokenStream::new(),
        };
        let fail = |stops: bool| {
            let stop = if stops || bail {
                quote!(__kavi_stop = true;)
            } else {
                TokenStream::new()
            };
            quote! {
                #message
                #slot.reject(&__kavi_message);
                #stop
            }
        };
        let regex = quote!(use #path::__private::regex::Regex as KaviRegex;);
        match &self.kind {
            RuleKind::Value(rule) => {
                let fail = fail(false);
                let rule = rewrite_rules(rule, v);
                quote_spanned! {self.span=>
                    if !__kavi_stop {
                        #regex
                        if let ::core::option::Option::Some(__kavi_inner) = #v::Checked::value(#value) {
                            if let ::core::result::Result::Err(__kavi_message) = #v::apply(&(#rule), __kavi_inner) {
                                #fail
                            }
                        }
                    }
                }
            }
            RuleKind::Presence(name) => {
                let fail = fail(true);
                quote_spanned! {self.span=>
                    if !__kavi_stop {
                        if let ::core::result::Result::Err(__kavi_message) = #v::presence::#name(#value) {
                            #fail
                        }
                    }
                }
            }
            RuleKind::Conditional(name, condition, refs) => {
                let fail = fail(true);
                let bindings: Vec<_> = refs
                    .iter()
                    .map(|ident| quote!(::core::option::Option::Some(#ident)))
                    .collect();
                let sources: Vec<_> = refs.iter().map(|ident| quote!(#ident)).collect();
                let check = quote! {
                    if #condition {
                        if let ::core::result::Result::Err(__kavi_message) = #v::presence::#name(#value) {
                            #fail
                        }
                    }
                };
                let gated = if refs.is_empty() {
                    check
                } else {
                    quote! {
                        if let (#(#bindings,)*) = (#(#sources,)*) {
                            #check
                        }
                    }
                };
                quote_spanned! {self.span=>
                    if !__kavi_stop {
                        #gated
                    }
                }
            }
            RuleKind::Cross(name, other) => {
                let fail = fail(false);
                let other_label = fields
                    .iter()
                    .zip(labels)
                    .find(|(field, _)| field.ident == *other)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_default();
                quote_spanned! {self.span=>
                    if !__kavi_stop {
                        if let (::core::option::Option::Some(__kavi_inner), ::core::option::Option::Some(__kavi_other)) = (
                            #v::Checked::value(#value),
                            #other.and_then(#v::Checked::value),
                        ) {
                            if let ::core::result::Result::Err(__kavi_message) = #v::apply(&#v::rules::#name(__kavi_other, #other_label), __kavi_inner) {
                                #fail
                            }
                        }
                    }
                }
            }
            RuleKind::Each(rules) => {
                let inner = rules.iter().map(|rule| {
                    rule.code(
                        v,
                        fields,
                        labels,
                        path,
                        bail,
                        quote!(__kavi_item),
                        quote!(__kavi_item_slot),
                    )
                });
                quote_spanned! {self.span=>
                    if !__kavi_stop {
                        if let ::core::option::Option::Some(__kavi_items) = #v::Checked::value(#value) {
                            for (__kavi_key, __kavi_index, __kavi_item) in #v::Items::items(__kavi_items) {
                                let mut __kavi_item_slot = #slot.item(&__kavi_key, __kavi_index);
                                let mut __kavi_stop = #v::Checked::presence(__kavi_item) == #v::Presence::Skipped;
                                #(#inner)*
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Points the built-in rules' `rules::` prefix at Kavi's rule module.
fn rewrite_rules(rule: &TokenStream, v: &TokenStream) -> TokenStream {
    let mut out = TokenStream::new();
    let mut tokens = rule.clone().into_iter().peekable();
    while let Some(token) = tokens.next() {
        match &token {
            proc_macro2::TokenTree::Ident(ident) if ident == "rules" => {
                let is_path =
                    matches!(tokens.peek(), Some(proc_macro2::TokenTree::Punct(punct)) if punct.as_char() == ':');
                if is_path {
                    out.extend(quote!(#v::rules));
                } else {
                    out.extend(std::iter::once(token));
                }
            }
            proc_macro2::TokenTree::Group(group) => {
                let mut rewritten = proc_macro2::Group::new(group.delimiter(), rewrite_rules(&group.stream(), v));
                rewritten.set_span(group.span());
                out.extend(std::iter::once(proc_macro2::TokenTree::Group(rewritten)));
            }
            _ => out.extend(std::iter::once(token)),
        }
    }
    out
}

/// Rewrites a condition's field names into the referenced values, and records them.
struct FieldRefs<'a> {
    names: &'a BTreeMap<String, usize>,
    found: Vec<Ident>,
}

impl VisitMut for FieldRefs<'_> {
    fn visit_expr_mut(&mut self, expr: &mut Expr) {
        if let Expr::Path(path) = expr
            && path.qself.is_none()
            && let Some(ident) = path.path.get_ident()
            && self.names.contains_key(ident.to_string().trim_start_matches("r#"))
        {
            let ident = ident.clone();
            if !self.found.contains(&ident) {
                self.found.push(ident.clone());
            }
            *expr = parse_quote!((*#ident));
            return;
        }
        syn::visit_mut::visit_expr_mut(self, expr);
    }
}

/// serde's `rename_all` cases.
#[derive(Clone, Copy)]
enum Case {
    Lower,
    Upper,
    Pascal,
    Camel,
    Snake,
    ScreamingSnake,
    Kebab,
    ScreamingKebab,
}

impl Case {
    fn parse(case: &str) -> syn::Result<Self> {
        Ok(match case {
            "lowercase" => Self::Lower,
            "UPPERCASE" => Self::Upper,
            "PascalCase" => Self::Pascal,
            "camelCase" => Self::Camel,
            "snake_case" => Self::Snake,
            "SCREAMING_SNAKE_CASE" => Self::ScreamingSnake,
            "kebab-case" => Self::Kebab,
            "SCREAMING-KEBAB-CASE" => Self::ScreamingKebab,
            other => {
                return Err(syn::Error::new(
                    Span::call_site(),
                    format!("unknown rename_all case `{other}`"),
                ));
            }
        })
    }

    /// Renames a snake_case field name, as serde does.
    fn apply(self, field: &str) -> String {
        match self {
            Self::Lower | Self::Snake => field.to_owned(),
            Self::Upper | Self::ScreamingSnake => field.to_ascii_uppercase(),
            Self::Pascal => {
                let mut out = String::new();
                let mut capitalize = true;
                for ch in field.chars() {
                    if ch == '_' {
                        capitalize = true;
                    } else if capitalize {
                        out.push(ch.to_ascii_uppercase());
                        capitalize = false;
                    } else {
                        out.push(ch);
                    }
                }
                out
            }
            Self::Camel => {
                let pascal = Self::Pascal.apply(field);
                let mut chars = pascal.chars();
                match chars.next() {
                    Some(first) => first.to_ascii_lowercase().to_string() + chars.as_str(),
                    None => String::new(),
                }
            }
            Self::Kebab => field.replace('_', "-"),
            Self::ScreamingKebab => field.to_ascii_uppercase().replace('_', "-"),
        }
    }
}

/// Returns the options of one `#[serde(..)]` attribute.
fn serde_metas(attr: &Attribute) -> syn::Result<Punctuated<Meta, Token![,]>> {
    attr.meta
        .require_list()?
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
}

/// Reads `name = "value"` or the `deserialize` half of `name(serialize = .., deserialize = ..)`.
fn deserialize_value(meta: &Meta) -> syn::Result<Option<String>> {
    match meta {
        Meta::NameValue(_) => Ok(Some(string_value(meta)?.value())),
        Meta::List(list) => {
            let mut found = None;
            list.parse_nested_meta(|nested| {
                let value: LitStr = nested.value()?.parse()?;
                if nested.path.is_ident("deserialize") {
                    found = Some(value.value());
                }
                Ok(())
            })?;
            Ok(found)
        }
        Meta::Path(_) => Err(syn::Error::new_spanned(meta, "expected a value")),
    }
}

fn string_expr(meta: &Meta) -> syn::Result<Expr> {
    match meta {
        Meta::NameValue(value) => Ok(value.value.clone()),
        _ => Err(syn::Error::new_spanned(meta, "expected `name = \"value\"`")),
    }
}

fn string_value(meta: &Meta) -> syn::Result<LitStr> {
    match string_expr(meta)? {
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(value),
            ..
        }) => Ok(value),
        other => Err(syn::Error::new_spanned(other, "expected a string literal")),
    }
}

fn string_path(expr: &Expr) -> syn::Result<ExprPath> {
    match expr {
        Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(value),
            ..
        }) => value.parse(),
        other => Err(syn::Error::new_spanned(other, "expected a function path in quotes")),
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
