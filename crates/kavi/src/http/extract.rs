//! Typed extraction from request metadata and bodies.
//!
//! [`FromRequestHead`] borrows a request without touching its body.
//! [`FromRequestBody`] reads the request's [`LoadedBody`], which the first
//! body read loads and every later read shares. Invoke them through
//! [`super::RequestExt::extract_head`] and [`super::RequestExt::extract_body`].
//! [`super::RequestExt::extract_head_with`] passes explicit options, such as a
//! configuration value. Extractors may await I/O or validation. Neither the
//! options nor the extractor future needs to be `Send` or `Sync`.
//!
//! An extractor that needs a service, such as a user lookup, reaches it through
//! the ambient [`crate::context`] or [`crate::service`], because it runs
//! inside the request's unit of work.
//!
//! Request and options lifetimes are independent. Outputs may borrow metadata
//! from the request, the options, or both. A request borrow prevents moving or
//! mutating the request while that borrow remains in use. Independent
//! lifetimes let options-only outputs avoid prolonging the request borrow;
//! relationships imposed by custom implementations are still enforced by Rust.
//!
//! The body's size is bounded by [`body_limit`](super::middleware::body_limit),
//! 2 MiB without it. Streaming form uploads use [`super::multipart::Multipart`].
//! With `typed-headers`, `TypedHeader` extracts a header through the
//! `headers::Header` trait without consuming the body.

#[cfg(feature = "typed-headers")]
use std::fmt;

#[cfg(feature = "typed-headers")]
use headers::{Header, HeaderMapExt, HeaderName};
use serde::de::DeserializeOwned;

use super::{
    HeaderMap, Request,
    input::{Input, InputError, JsonInput, LoadedBody},
};
use crate::Error;

/// Reads a JSON request body into `T`, or responds with JSON.
///
/// As an extractor it reads the request's loaded body as
/// [`RequestExt::json`](super::RequestExt::json) does, so `T` is an
/// [`Input`] struct or a list of them. Return the same type from a controller
/// to respond with any serializable value; see [`crate::http::IntoResponse`].
///
/// # Errors
///
/// Extraction fails with a `415` when the body isn't JSON, a `400` when it
/// doesn't parse, and [`InvalidInput`](super::input::InvalidInput), a `422`,
/// when it doesn't fit `T`.
#[derive(Clone, Debug)]
pub struct Json<T>(pub T);

impl<'r, T: JsonInput> FromRequestBody<'r> for Json<T> {
    type Error = Error;

    #[inline]
    async fn from_body(request: &'r Request, body: &LoadedBody) -> Result<Self, Self::Error> {
        body.json(request).await.map(Json)
    }
}

/// Extracts the route's parameters into `T`.
///
/// `T` may be one value, a tuple in parameter order, or a struct whose fields
/// name the parameters, such as a controller's `#[controller(params = T)]`
/// type. Domain parameters come before path parameters. A trailing optional
/// parameter the request left out is absent, so deserialize it into an
/// `Option`. Values are decoded by the router and are never interpreted as
/// query-string syntax. [`super::RequestExt::params`] reads them the same way.
///
/// # Errors
///
/// A parameter that doesn't parse, such as `/users/taylor` for a `u64`, is
/// [`ParamsError::Invalid`], which responds with a `404`, because there's no
/// such page. Parameters that don't fit `T` at all are a mistake in the code,
/// [`ParamsError::Mismatch`], as is extracting them for a request without a
/// route, [`ParamsError::Unrouted`]; both respond with a `500`.
pub struct Params<T>(pub T);

/// Errors produced when reading a route's parameters into a type.
#[derive(Debug, thiserror::Error)]
pub enum ParamsError {
    /// The request has no route, as for a fallback, so it has no parameters.
    #[error("the request has no route, so it has no route parameters")]
    Unrouted,
    /// A parameter doesn't parse as its type, so the page doesn't exist.
    #[error("a route parameter doesn't parse: {message}")]
    Invalid {
        /// What didn't parse.
        message: String,
    },
    /// The route's parameters don't fit the type.
    #[error("the route's parameters don't fit `{ty}`: {message}")]
    Mismatch {
        /// The type the parameters were read into.
        ty: &'static str,
        /// How they don't fit.
        message: String,
    },
}

impl ParamsError {
    /// Classifies a deserialization failure by what it blames.
    pub(crate) fn deserialize<T>(error: &crate::support::serde::Error) -> Self {
        match error.kind() {
            crate::support::serde::ErrorKind::Value => Self::Invalid {
                message: error.to_string(),
            },
            crate::support::serde::ErrorKind::Shape => Self::Mismatch {
                ty: std::any::type_name::<T>(),
                message: error.to_string(),
            },
        }
    }
}

impl<'r, 'o, T: DeserializeOwned, O: ?Sized> FromRequestHead<'r, 'o, O> for Params<T> {
    type Error = ParamsError;

    #[inline]
    async fn from_head(request: &'r Request, _: &'o O) -> Result<Self, Self::Error> {
        super::RequestExt::params(request).map(Params)
    }
}

/// Reads the query string into `T`, as [`RequestExt::query`](super::RequestExt::query) does.
///
/// # Errors
///
/// Fails with [`InvalidInput`](super::input::InvalidInput) as a `400` when the
/// query string doesn't fit `T`, and with a `400` for a malformed field name.
pub struct Query<T>(pub T);

impl<'r, 'o, T: Input, O: ?Sized> FromRequestHead<'r, 'o, O> for Query<T> {
    type Error = Error;

    #[inline]
    async fn from_head(request: &'r Request, _: &'o O) -> Result<Self, Self::Error> {
        super::RequestExt::query(request).await.map(Query)
    }
}

/// Reads the request body's exact bytes as [`bytes::Bytes`], or responds with them.
///
/// Returned from a controller, it responds with an `application/octet-stream`
/// body. Reading it shares the loaded body, so later reads still see it.
///
/// # Errors
///
/// Fails with a `415` for a multipart body, whose bytes aren't kept.
#[derive(Clone, Debug)]
pub struct Bytes(pub bytes::Bytes);

impl<'r> FromRequestBody<'r> for Bytes {
    type Error = Error;

    #[inline]
    async fn from_body(_: &'r Request, body: &LoadedBody) -> Result<Self, Self::Error> {
        raw(body).cloned().map(Bytes)
    }
}

/// Reads the request body as a UTF-8 [`String`], or responds with plain text.
///
/// As a response, `Text` accepts any body, including a streaming one, and
/// sends it as `text/plain; charset=utf-8`; extraction produces a
/// `Text<String>`. Reading it shares the loaded body, so later reads still see it.
///
/// # Errors
///
/// Fails with a `415` for a multipart body, whose bytes aren't kept, and a
/// `400` when the body isn't valid UTF-8.
#[derive(Clone, Debug)]
pub struct Text<B = String>(pub B);

impl<'r> FromRequestBody<'r> for Text {
    type Error = Error;

    async fn from_body(_: &'r Request, body: &LoadedBody) -> Result<Self, Self::Error> {
        let text = std::str::from_utf8(raw(body)?).map_err(|_| InputError::NotUtf8)?;
        Ok(Text(text.to_owned()))
    }
}

/// Returns the body's exact bytes, which a multipart body doesn't keep.
fn raw(body: &LoadedBody) -> Result<&bytes::Bytes, Error> {
    body.bytes().ok_or_else(|| {
        InputError::UnsupportedType {
            expected: "a body that isn't multipart",
        }
        .into()
    })
}

/// Extracts the raw [`HeaderMap`] from the request.
///
/// The default `RawHeaders` clones the headers. `RawHeaders<&HeaderMap>` borrows
/// them for the request lifetime without cloning. Both ignore the supplied options.
pub struct RawHeaders<T = HeaderMap>(pub T);

impl<'r, 'o, O: ?Sized> FromRequestHead<'r, 'o, O> for RawHeaders {
    type Error = std::convert::Infallible;

    #[inline]
    async fn from_head(request: &'r Request, _: &'o O) -> Result<Self, Self::Error> {
        Ok(Self(request.headers().clone()))
    }
}

impl<'r, 'o, O: ?Sized> FromRequestHead<'r, 'o, O> for RawHeaders<&'r HeaderMap> {
    type Error = std::convert::Infallible;

    #[inline]
    async fn from_head(request: &'r Request, _: &'o O) -> Result<Self, Self::Error> {
        Ok(Self(request.headers()))
    }
}

/// An owned, decoded HTTP header extracted without consuming the request body.
///
/// Header syntax and handling of repeated field values are determined by `T`'s
/// [`Header`] implementation. Parsing a credential does not authenticate it.
/// Some upstream credential types expose secrets when formatted with `Debug`.
/// For example, the upstream `Authorization` decoder uses the first field value
/// and its Bearer decoder does not fully validate the token grammar. Applications
/// must apply their own credential and duplicate-field policy before authentication.
/// Upstream `Range` decoding checks the byte-range prefix rather than fully
/// validating all ranges; consumers must validate ranges before using them.
///
/// Use [`Self::optional`] when absence is acceptable but malformed input is not.
/// This extractor ignores its options and does not require `Send` or `Sync`.
#[cfg(feature = "typed-headers")]
pub struct TypedHeader<T>(pub T);

#[cfg(feature = "typed-headers")]
impl<T: Header> TypedHeader<T> {
    /// Decodes a header when present, retaining invalid input as an error.
    ///
    /// # Errors
    ///
    /// Returns [`TypedHeaderError`] when a present header cannot be decoded.
    pub fn optional(headers: &HeaderMap) -> Result<Option<Self>, TypedHeaderError> {
        headers
            .typed_try_get::<T>()
            .map(|value| value.map(Self))
            .map_err(|source| TypedHeaderError {
                name: T::name(),
                reason: TypedHeaderErrorReason::Invalid(source),
            })
    }
}

#[cfg(feature = "typed-headers")]
impl<'r, 'o, T: Header, O: ?Sized> FromRequestHead<'r, 'o, O> for TypedHeader<T> {
    type Error = TypedHeaderError;

    async fn from_head(request: &'r Request, _: &'o O) -> Result<Self, Self::Error> {
        Self::optional(request.headers())?.ok_or_else(|| TypedHeaderError {
            name: T::name(),
            reason: TypedHeaderErrorReason::Missing,
        })
    }
}

/// The reason a typed header could not be extracted.
#[derive(Debug)]
#[cfg(feature = "typed-headers")]
pub enum TypedHeaderErrorReason {
    /// No field with the header name was present.
    Missing,
    /// The header implementation rejected the field values.
    Invalid(headers::Error),
}

/// A missing or invalid typed header, without its submitted value.
#[derive(Debug)]
#[cfg(feature = "typed-headers")]
pub struct TypedHeaderError {
    name: &'static HeaderName,
    reason: TypedHeaderErrorReason,
}

#[cfg(feature = "typed-headers")]
impl TypedHeaderError {
    /// Returns the name of the header that could not be extracted.
    pub fn name(&self) -> &HeaderName {
        self.name
    }

    /// Returns whether the header was missing or invalid.
    pub fn reason(&self) -> &TypedHeaderErrorReason {
        &self.reason
    }

    /// Returns whether the header was absent.
    pub fn is_missing(&self) -> bool {
        matches!(self.reason, TypedHeaderErrorReason::Missing)
    }
}

#[cfg(feature = "typed-headers")]
impl fmt::Display for TypedHeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            TypedHeaderErrorReason::Missing => write!(f, "missing {} header", self.name),
            TypedHeaderErrorReason::Invalid(_) => write!(f, "invalid {} header", self.name),
        }
    }
}

#[cfg(feature = "typed-headers")]
impl std::error::Error for TypedHeaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.reason {
            TypedHeaderErrorReason::Missing => None,
            TypedHeaderErrorReason::Invalid(source) => Some(source),
        }
    }
}

/// Extracts typed data from request metadata without consuming the body.
///
/// This trait is implemented by extractors that do **not** consume the body.
/// Extraction may await I/O, such as authentication or tenant lookup,
/// while borrowing the request immutably and preserving the body.
///
/// Built-in implementations include [`Query`], [`Params`], and [`RawHeaders`].
/// With the `cookies` feature, cookie jars are also available as head extractors.
/// See [`FromRequestBody`] for extractors that read the body.
///
/// `O` is the explicitly supplied options, defaulting to `()`. Options carry
/// limits and configuration; an extractor that needs a service reaches it
/// through the ambient [`crate::context`] or [`crate::service`]. Options are
/// borrowed for `'o`, independently of the request's `'r` lifetime.
/// Implementations can return values borrowing either input and can await I/O.
/// Implementations without options can be generic over any `O` and ignore it.
/// No `Clone`, `Send`, `Sync`, or `'static` bounds are required by this contract.
///
/// [`super::RequestExt::extract_head`] supplies unit options;
/// [`super::RequestExt::extract_head_with`] supplies the caller's options.
/// Options are never installed in request extensions by extraction.
#[allow(async_fn_in_trait)]
pub trait FromRequestHead<'r, 'o, O: ?Sized = ()>: Sized {
    /// The error type returned when extraction fails.
    type Error;

    /// Extracts the value while borrowing the request immutably. The body is preserved.
    async fn from_head(request: &'r Request, options: &'o O) -> Result<Self, Self::Error>;
}

/// Reads typed data from the request's loaded body.
///
/// The first body read loads the whole body into a [`LoadedBody`] under its
/// ceiling, and every later read in the same request shares it, so several
/// readers, in middleware and in the controller, can read the same body. The
/// request is borrowed immutably for metadata.
///
/// Built-in implementations include [`Json`], [`Bytes`], and [`Text`]. Reading
/// a body as it streams, without loading it, starts from
/// [`super::RequestExt::take_body`] instead, as [`super::multipart::Multipart`] does.
///
/// Outputs may borrow request metadata; data read from the body is owned by
/// the output or shared through [`bytes::Bytes`]. Implementations can await
/// service access without `Clone`, `Send`, `Sync`, or `'static` bounds.
#[allow(async_fn_in_trait)]
pub trait FromRequestBody<'r>: Sized {
    /// The error type returned when extraction fails.
    type Error: Into<Error>;

    /// Reads the value from the loaded body.
    async fn from_body(request: &'r Request, body: &LoadedBody) -> Result<Self, Self::Error>;
}

/// Errors produced when reading one route parameter.
#[derive(Debug, thiserror::Error)]
pub enum ParamError {
    /// The route has no parameter with this name, or the request left the
    /// optional parameter out, or the request has no route.
    #[error("missing route parameter: {name}")]
    Missing {
        /// The parameter name that was requested.
        name: String,
    },
    /// The value doesn't parse as the type, so the page doesn't exist.
    #[error("route parameter {name} doesn't parse: {message}")]
    Invalid {
        /// The parameter name.
        name: String,
        /// What didn't parse.
        message: String,
    },
    /// The type can't hold one parameter's value.
    #[error("route parameter {name} doesn't fit `{ty}`: {message}")]
    Mismatch {
        /// The parameter name.
        name: String,
        /// The type the value was read into.
        ty: &'static str,
        /// How it doesn't fit.
        message: String,
    },
}
