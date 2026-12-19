use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::{Attribute, Data, DeriveInput, Fields, LitBool, LitStr, Path, Token};

/// Expands `#[derive(Cookie)]`, implementing `TypedCookie` and `From<T> for Cookie`.
pub(super) fn expand(input: DeriveInput) -> syn::Result<TokenStream> {
    let ident = &input.ident;
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "a typed cookie takes no lifetimes or type parameters, because its value is owned and has one shape",
        ));
    }
    let plain = shape(&input)?;
    let options = Options::parse(&input.attrs, ident)?;
    let path = &options.krate;
    let name = &options.name;
    let encrypted = !options.plain;
    let format = if plain {
        quote!(#path::__private::cookie::Format::Plain)
    } else {
        quote!(#path::__private::cookie::Format::Json)
    };
    let attributes = options.attributes(path);
    Ok(quote! {
        #[automatically_derived]
        impl #path::http::cookie::TypedCookie for #ident {
            const NAME: &'static str = #name;
            const __FORMAT: #path::__private::cookie::Format = #format;
            const __ENCRYPTED: bool = #encrypted;

            #[inline]
            fn __attributes(cookie: #path::http::cookie::Cookie) -> #path::http::cookie::Cookie {
                cookie #(#attributes)*
            }
        }

        #[automatically_derived]
        impl ::core::convert::From<#ident> for #path::http::cookie::Cookie {
            #[inline]
            fn from(value: #ident) -> Self {
                #path::__private::cookie::cookie(&value)
            }
        }
    })
}

/// Reports whether the type's value is plain text (`true`) or JSON (`false`).
fn shape(input: &DeriveInput) -> syn::Result<bool> {
    let unit = || {
        syn::Error::new_spanned(
            &input.ident,
            "a typed cookie needs a value: use a fieldless enum, a one-field tuple struct such as `struct Seen(bool)`, or a struct with named fields",
        )
    };
    match &input.data {
        Data::Enum(data) if data.variants.is_empty() => Err(unit()),
        Data::Enum(data) => Ok(data
            .variants
            .iter()
            .all(|variant| matches!(variant.fields, Fields::Unit))),
        Data::Struct(data) => match &data.fields {
            Fields::Unit => Err(unit()),
            Fields::Unnamed(fields) if fields.unnamed.is_empty() => Err(unit()),
            Fields::Unnamed(fields) => Ok(fields.unnamed.len() == 1),
            Fields::Named(fields) if fields.named.is_empty() => Err(unit()),
            Fields::Named(_) => Ok(false),
        },
        Data::Union(_) => Err(syn::Error::new_spanned(&input.ident, "a union can't be a typed cookie")),
    }
}

/// The options of `#[cookie(..)]`.
struct Options {
    name: LitStr,
    path: Option<LitStr>,
    domain: Option<LitStr>,
    secure: Option<bool>,
    http_only: Option<bool>,
    same_site: Option<SameSite>,
    lifetime: Option<Lifetime>,
    plain: bool,
    krate: Path,
}

enum SameSite {
    Lax,
    Strict,
    None,
}

enum Lifetime {
    MaxAge(jiff::Span),
    Forever,
}

impl Options {
    fn parse(attrs: &[Attribute], ident: &syn::Ident) -> syn::Result<Self> {
        let mut found = attrs.iter().filter(|attr| attr.path().is_ident("cookie"));
        let Some(attr) = found.next() else {
            return Err(syn::Error::new_spanned(
                ident,
                "name the cookie with `#[cookie(name = \"theme\")]`",
            ));
        };
        if let Some(extra) = found.next() {
            return Err(syn::Error::new_spanned(extra, "`#[cookie(..)]` may only be given once"));
        }
        let mut name = None;
        let mut path = None;
        let mut domain = None;
        let mut secure = None;
        let mut http_only = None;
        let mut same_site = None;
        let mut lifetime = None;
        let mut plain = false;
        let mut krate = None;
        attr.parse_nested_meta(|meta| {
            let key = meta
                .path
                .get_ident()
                .map(ToString::to_string)
                .unwrap_or_default();
            let once = |set: bool| {
                if set {
                    Err(meta.error(format!("`{key}` may only be given once")))
                } else {
                    Ok(())
                }
            };
            match key.as_str() {
                "name" => {
                    once(name.is_some())?;
                    let value = meta.value()?.parse::<LitStr>()?;
                    check_name(&value)?;
                    name = Some(value);
                }
                "path" => {
                    once(path.is_some())?;
                    path = Some(meta.value()?.parse::<LitStr>()?);
                }
                "domain" => {
                    once(domain.is_some())?;
                    domain = Some(meta.value()?.parse::<LitStr>()?);
                }
                "secure" => {
                    once(secure.is_some())?;
                    secure = Some(flag(&meta)?);
                }
                "http_only" => {
                    once(http_only.is_some())?;
                    http_only = Some(flag(&meta)?);
                }
                "same_site" => {
                    once(same_site.is_some())?;
                    let value = meta.value()?.parse::<LitStr>()?;
                    same_site = Some(match value.value().as_str() {
                        "lax" => SameSite::Lax,
                        "strict" => SameSite::Strict,
                        "none" => SameSite::None,
                        _ => {
                            return Err(syn::Error::new_spanned(
                                value,
                                "expected `\"lax\"`, `\"strict\"`, or `\"none\"`",
                            ));
                        }
                    });
                }
                "max_age" | "forever" => {
                    if lifetime.is_some() {
                        return Err(meta.error("give one of `max_age` and `forever`"));
                    }
                    lifetime = Some(if key == "forever" {
                        Lifetime::Forever
                    } else {
                        Lifetime::MaxAge(max_age(&meta.value()?.parse::<LitStr>()?)?)
                    });
                }
                "plain" => {
                    once(plain)?;
                    plain = true;
                }
                "crate" => {
                    once(krate.is_some())?;
                    krate = Some(meta.value()?.parse::<LitStr>()?.parse::<Path>()?);
                }
                _ => {
                    return Err(meta.error(
                        "expected `name`, `path`, `domain`, `secure`, `http_only`, `same_site`, `max_age`, `forever`, `plain`, or `crate`",
                    ));
                }
            }
            Ok(())
        })?;
        let name = name.ok_or_else(|| syn::Error::new_spanned(attr, "name the cookie with `name = \"theme\"`"))?;
        let options = Self {
            name,
            path,
            domain,
            secure,
            http_only,
            same_site,
            lifetime,
            plain,
            krate: krate.unwrap_or_else(|| syn::parse_quote!(::kavi)),
        };
        options.check_browser_rules()?;
        Ok(options)
    }

    /// Enforces the attributes browsers require of `SameSite=None` and of the
    /// `__Secure-` and `__Host-` name prefixes.
    fn check_browser_rules(&self) -> syn::Result<()> {
        if matches!(self.same_site, Some(SameSite::None)) && self.secure != Some(true) {
            return Err(syn::Error::new_spanned(
                &self.name,
                "browsers only keep a `same_site = \"none\"` cookie when it's `secure`",
            ));
        }
        let name = self.name.value().to_ascii_lowercase();
        let host = name.starts_with("__host-");
        if (host || name.starts_with("__secure-")) && self.secure != Some(true) {
            return Err(syn::Error::new_spanned(
                &self.name,
                "browsers only keep a cookie with this prefix when it's `secure`",
            ));
        }
        if host && (self.path.as_ref().map(LitStr::value).as_deref() != Some("/") || self.domain.is_some()) {
            return Err(syn::Error::new_spanned(
                &self.name,
                "browsers only keep a `__Host-` cookie with `path = \"/\"` and no `domain`",
            ));
        }
        Ok(())
    }

    /// Returns the builder calls that apply the declared attributes.
    fn attributes(&self, krate: &Path) -> Vec<TokenStream> {
        let mut calls = Vec::new();
        if let Some(path) = &self.path {
            calls.push(quote!(.path(#path)));
        }
        if let Some(domain) = &self.domain {
            calls.push(quote!(.domain(#domain)));
        }
        if let Some(secure) = self.secure {
            calls.push(quote!(.secure(#secure)));
        }
        if let Some(http_only) = self.http_only {
            calls.push(quote!(.http_only(#http_only)));
        }
        if let Some(same_site) = &self.same_site {
            let variant = match same_site {
                SameSite::Lax => quote!(Lax),
                SameSite::Strict => quote!(Strict),
                SameSite::None => quote!(None),
            };
            calls.push(quote!(.same_site(#krate::http::cookie::SameSite::#variant)));
        }
        match &self.lifetime {
            Some(Lifetime::Forever) => calls.push(quote!(.forever())),
            Some(Lifetime::MaxAge(span)) => {
                let units = [
                    ("years", i64::from(span.get_years())),
                    ("months", i64::from(span.get_months())),
                    ("weeks", i64::from(span.get_weeks())),
                    ("days", i64::from(span.get_days())),
                    ("hours", i64::from(span.get_hours())),
                    ("minutes", span.get_minutes()),
                    ("seconds", span.get_seconds()),
                    ("milliseconds", span.get_milliseconds()),
                    ("microseconds", span.get_microseconds()),
                    ("nanoseconds", span.get_nanoseconds()),
                ]
                .into_iter()
                .filter(|(_, value)| *value != 0)
                .map(|(unit, value)| {
                    let unit = syn::Ident::new(unit, Span::call_site());
                    quote!(.#unit(#value))
                });
                calls.push(quote!(.max_age(#krate::__private::cookie::Span::new() #(#units)*)));
            }
            None => {}
        }
        calls
    }
}

/// Reads `secure` as `true`, or `secure = false`.
fn flag(meta: &syn::meta::ParseNestedMeta<'_>) -> syn::Result<bool> {
    if meta.input.peek(Token![=]) {
        Ok(meta.value()?.parse::<LitBool>()?.value)
    } else {
        Ok(true)
    }
}

/// Checks that the name is an RFC 6265 token, which browsers accept unchanged.
fn check_name(name: &LitStr) -> syn::Result<()> {
    let value = name.value();
    let invalid = value.chars().find(|&c| {
        !c.is_ascii_graphic()
            || matches!(
                c,
                '(' | ')' | '<' | '>' | '@' | ',' | ';' | ':' | '\\' | '"' | '/' | '[' | ']' | '?' | '=' | '{' | '}'
            )
    });
    match invalid {
        _ if value.is_empty() => Err(syn::Error::new_spanned(name, "a cookie's name can't be empty")),
        Some(c) => Err(syn::Error::new_spanned(
            name,
            format!("a cookie's name can't contain {c:?}; use letters, digits, and `-`, `_`, or `.`"),
        )),
        None => Ok(()),
    }
}

/// Parses `max_age = "30d"` as a positive jiff span.
fn max_age(value: &LitStr) -> syn::Result<jiff::Span> {
    let span = value.value().parse::<jiff::Span>().map_err(|error| {
        syn::Error::new_spanned(
            value,
            format!("expected a duration such as `\"30d\"` or `\"2h 30m\"`: {error}"),
        )
    })?;
    if span.is_negative() || span.is_zero() {
        return Err(syn::Error::new_spanned(
            value,
            "a cookie's `max_age` must be positive; remove a cookie with its `removal()`",
        ));
    }
    Ok(span)
}
