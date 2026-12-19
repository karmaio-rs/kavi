//! Cookies declared as types with `#[derive(Cookie)]`.

use serde::{Serialize, de::DeserializeOwned};

use crate::http::Request;

use super::{Cookie, Mode, Removal, open, parse, value};

/// A cookie declared as a type, read with
/// [`RequestExt::cookie`](crate::http::RequestExt::cookie) and sent with
/// [`ResponseExt::with_cookie`](crate::http::ResponseExt::with_cookie).
///
/// Derive it with [`#[derive(Cookie)]`](macro@super::Cookie), which names the
/// cookie, declares its attributes, and chooses whether it's encrypted. Only
/// the derive implements it.
///
/// ```rust
/// use kavi::http::{Request, RequestExt, ResponseExt, Text, cookie::{Cookie, TypedCookie}};
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Cookie, Serialize, Deserialize)]
/// #[cookie(name = "tour", path = "/admin", max_age = "30d")]
/// struct Tour {
///     step: u8,
/// }
///
/// async fn next_step(request: &mut Request) -> impl kavi::http::IntoResponse {
///     match request.cookie::<Tour>() {
///         Some(Tour { step }) if step >= 3 => Text("Done").without_cookie(Tour::removal()),
///         Some(Tour { step }) => Text("Next").with_cookie(Tour { step: step + 1 }),
///         None => Text("Start").with_cookie(Tour { step: 1 }),
///     }
/// }
/// ```
pub trait TypedCookie: Serialize + DeserializeOwned {
    /// The cookie's name, from `#[cookie(name = "..")]`.
    const NAME: &'static str;

    #[doc(hidden)]
    const __FORMAT: Format;

    #[doc(hidden)]
    const __ENCRYPTED: bool;

    #[doc(hidden)]
    fn __attributes(cookie: Cookie) -> Cookie;

    /// Returns the removal of this cookie, with the path and domain it's sent
    /// with, for [`ResponseExt::without_cookie`](crate::http::ResponseExt::without_cookie).
    #[inline]
    fn removal() -> Removal {
        Removal::from(Self::__attributes(Cookie::new(Self::NAME, "")))
    }
}

/// How a typed cookie's value is written, chosen by the type's shape.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Plain text, for fieldless enums and one-field tuple structs.
    Plain,
    /// JSON, for structs with named fields, tuple structs, and enums with data.
    Json,
}

/// Builds the cookie that sends `value`, for the derive's `From` implementation.
///
/// A value that can't be written fails the response when it's sent.
pub(crate) fn build<T: TypedCookie>(value: &T) -> Cookie {
    let mode = if T::__ENCRYPTED { Mode::Encrypted } else { Mode::Plain };
    let mut cookie = match encode(value) {
        Ok(text) => Cookie::new(T::NAME, text),
        Err(error) => {
            let mut cookie = Cookie::new(T::NAME, "");
            cookie.failure = Some(error);
            cookie
        }
    };
    cookie.mode = mode;
    T::__attributes(cookie)
}

fn encode<T: TypedCookie>(value: &T) -> Result<String, value::ValueError> {
    match T::__FORMAT {
        Format::Plain => value::to_string(value),
        Format::Json => serde_json::to_string(value).map_err(|error| value::ValueError::new(error.to_string())),
    }
}

fn decode<T: TypedCookie>(text: &str) -> Option<T> {
    match T::__FORMAT {
        Format::Plain => value::from_str(text).ok(),
        Format::Json => serde_json::from_str(text).ok(),
    }
}

/// Returns the first value the request sent for `T` that decrypts, when `T`
/// is encrypted, and decodes.
pub(crate) fn read<T: TypedCookie>(request: &Request) -> Option<T> {
    let mut values = parse(request.headers()).filter(|cookie| cookie.name() == T::NAME);
    if !T::__ENCRYPTED {
        return values.find_map(|cookie| decode(cookie.value()));
    }
    let encrypter = crate::context::installed()?
        .app()
        .services
        .built::<crate::crypt::Encrypter>()
        .ok()?;
    values.find_map(|cookie| decode(&open(&encrypter, T::NAME, cookie.value())?))
}

/// Support for `#[derive(Cookie)]`.
#[doc(hidden)]
pub mod generated {
    pub use super::Format;
    pub use jiff::Span;

    use super::{Cookie, TypedCookie};

    /// Builds the cookie that sends `value`.
    #[inline]
    pub fn cookie<T: TypedCookie>(value: &T) -> Cookie {
        super::build(value)
    }
}
