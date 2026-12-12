//! Typed extraction from request metadata and bodies.
//!
//! [`FromRequestHead`] borrows a request without consuming its body.
//! [`FromRequestBody`] receives the remaining body by ownership. Invoke them
//! through [`super::RequestExt::extract_head`] and [`super::RequestExt::extract_body`].
//! Extractor failures remain typed and can be converted into [`crate::Error`].
//! [`super::RequestExt::extract_head_with`] and
//! [`super::RequestExt::extract_body_with`] pass explicit options, such as
//! limits or a configuration value. Extractors may await I/O or validation.
//! Neither the options nor the extractor future needs to be `Send` or `Sync`.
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
//! Body extractors may borrow metadata or options, but must own data from
//! their consumed body.
//!
//! Buffered body extractors accept [`BufferedBodyLimit`] as their options;
//! streaming multipart extraction accepts [`super::multipart::MultipartLimits`].
//! Unit options use fixed defaults. These extractors do not inspect extensions
//! for limits.
//!
//! Streaming form uploads use [`super::multipart::Multipart`].
//! With `typed-headers`, `TypedHeader` extracts a header through the
//! `headers::Header` trait without consuming the body.

#[cfg(feature = "typed-headers")]
use std::fmt;

#[cfg(feature = "typed-headers")]
use headers::{Header, HeaderMapExt, HeaderName};
use serde::de::DeserializeOwned;

use super::{
    Body, HeaderMap, Request,
    body::{BufferedBodyLimit, CollectError, Error as BodySourceError},
};

/// Extracts and deserializes a JSON request body.
///
/// Checks that the `Content-Type` header is `application/json` before consuming the body.
/// The body is collected and deserialized into `T`.
/// Pass [`BufferedBodyLimit`] as the extraction options to configure the
/// collection budget; unit options use 2 MiB.
/// Return the same type from a controller to respond with JSON; see
/// [`crate::http::IntoResponse`].
///
/// # Errors
///
/// Returns [`JsonError::WrongContentType`] if the content type is not JSON,
/// [`JsonError::Body`] if body collection fails, or
/// [`JsonError::Deserialize`] if deserialization fails.
#[derive(Clone, Debug)]
pub struct Json<T>(pub T);

/// Errors produced by the [`Json`] extractor.
#[derive(Debug, thiserror::Error)]
pub enum JsonError {
    /// The request content type is not `application/json`.
    #[error("expected application/json content type")]
    WrongContentType,
    /// The body could not be collected.
    #[error("failed to collect body: {0}")]
    Body(#[from] CollectError<BodySourceError>),
    /// The body could not be deserialized into the target type.
    #[error("failed to deserialize JSON: {0}")]
    Deserialize(#[from] serde_json::Error),
}

impl<'r, 'o, T: DeserializeOwned> FromRequestBody<'r, 'o> for Json<T> {
    type Error = JsonError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'o ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 'o, T: DeserializeOwned> FromRequestBody<'r, 'o, BufferedBodyLimit> for Json<T> {
    type Error = JsonError;

    async fn from_body(request: &'r Request, body: Body, limit: &'o BufferedBodyLimit) -> Result<Self, Self::Error> {
        // Check content type
        if !super::content_type::parse(request.headers()).is_some_and(|m| {
            m.type_() == mime::APPLICATION && (m.subtype() == mime::JSON || m.suffix() == Some(mime::JSON))
        }) {
            return Err(JsonError::WrongContentType);
        }

        // Collection budgets remain subject to independently enforced stream ceilings.
        let collected = body.collect(limit.0).await?;
        let value = serde_json::from_slice(collected.bytes())?;
        Ok(Json(value))
    }
}

/// Extracts and deserializes a form-urlencoded request body.
///
/// Checks that the `Content-Type` header is `application/x-www-form-urlencoded` before consuming the body.
/// Pass [`BufferedBodyLimit`] as the extraction options to configure the
/// collection budget; unit options use 2 MiB.
///
/// # Errors
///
/// Returns [`FormError::WrongContentType`] if the content type is not form,
/// [`FormError::Body`] if body collection fails, or
/// [`FormError::Deserialize`] if deserialization fails.
pub struct Form<T>(pub T);

/// Errors produced by the [`Form`] extractor.
#[derive(Debug, thiserror::Error)]
pub enum FormError {
    /// The request content type is not `application/x-www-form-urlencoded`.
    #[error("expected application/x-www-form-urlencoded content type")]
    WrongContentType,
    /// The body could not be collected.
    #[error("failed to collect body: {0}")]
    Body(#[from] CollectError<BodySourceError>),
    /// The body could not be deserialized into the target type.
    #[error("failed to deserialize form: {0}")]
    Deserialize(#[from] serde_qs::Error),
}

impl<'r, 'o, T: DeserializeOwned> FromRequestBody<'r, 'o> for Form<T> {
    type Error = FormError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'o ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 'o, T: DeserializeOwned> FromRequestBody<'r, 'o, BufferedBodyLimit> for Form<T> {
    type Error = FormError;

    async fn from_body(request: &'r Request, body: Body, limit: &'o BufferedBodyLimit) -> Result<Self, Self::Error> {
        if super::content_type::parse(request.headers())
            .is_none_or(|m| m.essence_str() != "application/x-www-form-urlencoded")
        {
            return Err(FormError::WrongContentType);
        }

        let collected = body.collect(limit.0).await?;
        let value = serde_qs::from_bytes(collected.bytes())?;
        Ok(Form(value))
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

/// Extracts and deserializes query string parameters.
///
/// Uses `serde_qs` for deserialization, which supports nested structures.
///
/// # Errors
///
/// Returns [`QueryError`] if deserialization fails.
pub struct Query<T>(pub T);

/// Errors produced by the [`Query`] extractor.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// The query string could not be deserialized.
    #[error("failed to deserialize query string: {0}")]
    Deserialize(#[from] serde_qs::Error),
}

impl<'r, 'o, T: DeserializeOwned, O: ?Sized> FromRequestHead<'r, 'o, O> for Query<T> {
    type Error = QueryError;

    #[inline]
    async fn from_head(request: &'r Request, _: &'o O) -> Result<Self, Self::Error> {
        let query = request.uri().query().unwrap_or("");
        let value = serde_qs::from_str(query)?;
        Ok(Query(value))
    }
}

/// Extracts the raw request body as [`bytes::Bytes`].
///
/// Returned from a controller, it responds with an
/// `application/octet-stream` body. This consumes the remaining body. Subsequent body extraction sees an empty
/// body unless application code explicitly replaces it.
/// Pass [`BufferedBodyLimit`] as the extraction options to configure the
/// collection budget; unit options use 2 MiB.
///
/// # Errors
///
/// Returns [`BodyError`] if body collection fails.
#[derive(Clone, Debug)]
pub struct Bytes(pub bytes::Bytes);

/// Errors produced by the [`Bytes`] extractor.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    /// The body could not be collected.
    #[error("failed to collect body: {0}")]
    Collect(#[from] CollectError<BodySourceError>),
}

impl<'r, 'o> FromRequestBody<'r, 'o> for Bytes {
    type Error = BodyError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'o ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 'o> FromRequestBody<'r, 'o, BufferedBodyLimit> for Bytes {
    type Error = BodyError;

    async fn from_body(_: &'r Request, body: Body, limit: &'o BufferedBodyLimit) -> Result<Self, Self::Error> {
        let collected = body.collect(limit.0).await?;
        Ok(Bytes(collected.into_parts().0))
    }
}

/// Extracts the request body as a UTF-8 [`String`], or responds with plain text.
///
/// As a response, `Text` accepts any body, including a streaming one, and
/// sends it as `text/plain; charset=utf-8`; extraction produces a
/// `Text<String>`. This consumes the remaining body. Subsequent body extraction sees an empty
/// body unless application code explicitly replaces it.
/// Pass [`BufferedBodyLimit`] as the extraction options to configure the
/// collection budget; unit options use 2 MiB.
///
/// # Errors
///
/// Returns [`TextError::Body`] if body collection fails,
/// or [`TextError::Utf8`] if the body is not valid UTF-8.
#[derive(Clone, Debug)]
pub struct Text<B = String>(pub B);

/// Errors produced by the [`Text`] extractor.
#[derive(Debug, thiserror::Error)]
pub enum TextError {
    /// The body could not be collected.
    #[error("failed to collect body: {0}")]
    Body(#[from] CollectError<BodySourceError>),
    /// The body is not valid UTF-8.
    #[error("body is not valid UTF-8: {0}")]
    Utf8(#[from] std::str::Utf8Error),
}

impl<'r, 'o> FromRequestBody<'r, 'o> for Text {
    type Error = TextError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'o ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 'o> FromRequestBody<'r, 'o, BufferedBodyLimit> for Text {
    type Error = TextError;

    async fn from_body(_: &'r Request, body: Body, limit: &'o BufferedBodyLimit) -> Result<Self, Self::Error> {
        let collected = body.collect(limit.0).await?;
        let bytes = collected.into_parts().0;
        let text = String::from_utf8(Vec::from(bytes)).map_err(|error| error.utf8_error())?;
        Ok(Text(text))
    }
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
/// JSON extraction consumes the body instead.
/// See [`FromRequestBody`] for body-consuming extractors.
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

/// Extracts typed data from the request body.
///
/// This trait is implemented by extractors that **consume** the body.
/// The remaining body is passed by ownership. A subsequent extraction sees an
/// empty body unless middleware or application code has explicitly replaced it.
/// The request is borrowed immutably for metadata.
/// When invoked through [`super::RequestExt::extract_body`], the request body has already been replaced with an empty body.
///
/// Built-in implementations include [`Json`], [`Form`], [`Bytes`], [`Text`], and [`super::multipart::Multipart`].
///
/// `O` and the independent request and options lifetimes follow [`FromRequestHead`].
/// Outputs may borrow request metadata or options; data read from the separately
/// owned body must remain owned by the output. Extraction does not lend buffers
/// from a collected body. Implementations can await service access and body I/O
/// without `Clone`, `Send`, `Sync`, or `'static` bounds.
///
/// [`super::RequestExt::extract_body`] supplies unit options;
/// [`super::RequestExt::extract_body_with`] supplies the caller's options.
#[allow(async_fn_in_trait)]
pub trait FromRequestBody<'r, 'o, O: ?Sized = ()>: Sized {
    /// The error type returned when extraction fails.
    type Error;

    /// Extracts the value from the request body.
    ///
    /// The separately owned body is consumed by this call.
    /// The borrowed request retains its head and extensions throughout extraction.
    /// Trailers are available via the [`vakya::body::Collected`] result.
    async fn from_body(request: &'r Request, body: Body, options: &'o O) -> Result<Self, Self::Error>;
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
