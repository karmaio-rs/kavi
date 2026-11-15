//! Typed extraction from request metadata and bodies.
//!
//! [`FromRequestHead`] borrows a request without consuming its body.
//! [`FromRequestBody`] receives the remaining body by ownership. Invoke them
//! through [`super::RequestExt::extract_head`] and [`super::RequestExt::extract_body`].
//! Extractor failures remain typed and can be converted into [`crate::Error`].
//! Service-aware calls use [`super::RequestExt::extract_head_with`] and
//! [`super::RequestExt::extract_body_with`] with an explicit borrowed service or
//! dependency root. Extractors may await resource acquisition or validation.
//! Neither the context nor the extractor future needs to be `Send` or `Sync`.
//!
//! Request and context lifetimes are independent. Outputs may borrow metadata
//! from the request, services from the context, or both. A request borrow prevents
//! moving or mutating the request while that borrow remains in use. Independent
//! lifetimes let context-only outputs avoid prolonging the request borrow;
//! relationships imposed by custom implementations are still enforced by Rust.
//! Body extractors
//! may borrow metadata or context, but must own data from their consumed body.
//!
//! Buffered body extractors accept [`BufferedBodyLimit`] as their explicit context;
//! streaming multipart extraction accepts [`super::multipart::MultipartLimits`].
//! Unit context uses fixed defaults. Application services and configuration stay
//! outside the request; these extractors do not inspect extensions for limits.
//!
//! Streaming form uploads use [`super::multipart::Multipart`].
//! With `typed-headers`, `TypedHeader` extracts a header through the
//! `headers::Header` trait without consuming the body.

#[cfg(feature = "typed-headers")]
use std::fmt;

#[cfg(feature = "typed-headers")]
use headers::{Header, HeaderMapExt, HeaderName};
use serde::de::DeserializeOwned;

use crate::dispatch::Provide;

use super::{
    Body, HeaderMap, Request, RoutingInfo,
    body::{BufferedBodyLimit, CollectError, Error as BodySourceError},
};

/// Extracts and deserializes a JSON request body.
///
/// Checks that the `Content-Type` header is `application/json` before consuming the body.
/// The body is collected and deserialized into `T`.
/// Pass [`BufferedBodyLimit`] to explicit-context extraction to configure the
/// collection budget; unit context uses 2 MiB.
/// Use [`crate::http::response::JsonResponse`] to return JSON from a controller.
///
/// # Errors
///
/// Returns [`JsonError::WrongContentType`] if the content type is not JSON,
/// [`JsonError::Body`] if body collection fails, or
/// [`JsonError::Deserialize`] if deserialization fails.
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

impl<'r, 's, T: DeserializeOwned> FromRequestBody<'r, 's> for Json<T> {
    type Error = JsonError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'s ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 's, T: DeserializeOwned> FromRequestBody<'r, 's, BufferedBodyLimit> for Json<T> {
    type Error = JsonError;

    async fn from_body(request: &'r Request, body: Body, limit: &'s BufferedBodyLimit) -> Result<Self, Self::Error> {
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
/// Pass [`BufferedBodyLimit`] to explicit-context extraction to configure the
/// collection budget; unit context uses 2 MiB.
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

impl<'r, 's, T: DeserializeOwned> FromRequestBody<'r, 's> for Form<T> {
    type Error = FormError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'s ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 's, T: DeserializeOwned> FromRequestBody<'r, 's, BufferedBodyLimit> for Form<T> {
    type Error = FormError;

    async fn from_body(request: &'r Request, body: Body, limit: &'s BufferedBodyLimit) -> Result<Self, Self::Error> {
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

/// Extracts typed path parameters from the matched route.
///
/// The router populates the path parameters before the controller is called.
/// This extractor deserializes them into `T`.
///
/// Supports structs and maps by parameter name, tuples and sequences in capture
/// order, and scalar values when exactly one parameter was captured. Values are
/// decoded by the router and are never interpreted as query-string syntax.
///
/// # Errors
///
/// Returns [`PathError::Missing`] if routing metadata is absent, or
/// [`PathError::Deserialize`] if deserialization fails.
pub struct Path<T>(pub T);

/// Errors produced by the [`Path`] extractor.
#[derive(Debug, thiserror::Error)]
pub enum PathError {
    /// The request has not been routed.
    #[error("routing metadata is missing")]
    Missing,
    /// The path parameters could not be deserialized.
    #[error("failed to deserialize path parameters: {0}")]
    Deserialize(#[from] serde::de::value::Error),
}

impl<'r, 's, T: DeserializeOwned, S: ?Sized> FromRequestHead<'r, 's, S> for Path<T> {
    type Error = PathError;

    #[inline]
    async fn from_head(request: &'r Request, _: &'s S) -> Result<Self, Self::Error> {
        let params = request.extensions().get::<RoutingInfo>().ok_or(PathError::Missing)?;
        let value = T::deserialize(crate::support::serde::Pairs(params.params()))?;
        Ok(Path(value))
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

impl<'r, 's, T: DeserializeOwned, S: ?Sized> FromRequestHead<'r, 's, S> for Query<T> {
    type Error = QueryError;

    #[inline]
    async fn from_head(request: &'r Request, _: &'s S) -> Result<Self, Self::Error> {
        let query = request.uri().query().unwrap_or("");
        let value = serde_qs::from_str(query)?;
        Ok(Query(value))
    }
}

/// Extracts the raw request body as [`bytes::Bytes`].
///
/// This consumes the remaining body. Subsequent body extraction sees an empty
/// body unless application code explicitly replaces it.
/// Pass [`BufferedBodyLimit`] to explicit-context extraction to configure the
/// collection budget; unit context uses 2 MiB.
///
/// # Errors
///
/// Returns [`BodyError`] if body collection fails.
pub struct Bytes(pub bytes::Bytes);

/// Errors produced by the [`Bytes`] extractor.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    /// The body could not be collected.
    #[error("failed to collect body: {0}")]
    Collect(#[from] CollectError<BodySourceError>),
}

impl<'r, 's> FromRequestBody<'r, 's> for Bytes {
    type Error = BodyError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'s ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 's> FromRequestBody<'r, 's, BufferedBodyLimit> for Bytes {
    type Error = BodyError;

    async fn from_body(_: &'r Request, body: Body, limit: &'s BufferedBodyLimit) -> Result<Self, Self::Error> {
        let collected = body.collect(limit.0).await?;
        Ok(Bytes(collected.into_parts().0))
    }
}

/// Extracts the request body as a UTF-8 [`String`].
///
/// This consumes the remaining body. Subsequent body extraction sees an empty
/// body unless application code explicitly replaces it.
/// Pass [`BufferedBodyLimit`] to explicit-context extraction to configure the
/// collection budget; unit context uses 2 MiB.
///
/// # Errors
///
/// Returns [`TextError::Body`] if body collection fails,
/// or [`TextError::Utf8`] if the body is not valid UTF-8.
pub struct Text(pub String);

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

impl<'r, 's> FromRequestBody<'r, 's> for Text {
    type Error = TextError;

    #[inline]
    async fn from_body(request: &'r Request, body: Body, _: &'s ()) -> Result<Self, Self::Error> {
        Self::from_body(request, body, &BufferedBodyLimit::default()).await
    }
}

impl<'r, 's> FromRequestBody<'r, 's, BufferedBodyLimit> for Text {
    type Error = TextError;

    async fn from_body(_: &'r Request, body: Body, limit: &'s BufferedBodyLimit) -> Result<Self, Self::Error> {
        let collected = body.collect(limit.0).await?;
        let bytes = collected.into_parts().0;
        let text = String::from_utf8(Vec::from(bytes)).map_err(|error| error.utf8_error())?;
        Ok(Text(text))
    }
}

/// Extracts the raw [`HeaderMap`] from the request.
///
/// The default `RawHeaders` clones the headers. `RawHeaders<&HeaderMap>` borrows
/// them for the request lifetime without cloning. Both ignore the supplied context.
pub struct RawHeaders<T = HeaderMap>(pub T);

impl<'r, 's, S: ?Sized> FromRequestHead<'r, 's, S> for RawHeaders {
    type Error = std::convert::Infallible;

    #[inline]
    async fn from_head(request: &'r Request, _: &'s S) -> Result<Self, Self::Error> {
        Ok(Self(request.headers().clone()))
    }
}

impl<'r, 's, S: ?Sized> FromRequestHead<'r, 's, S> for RawHeaders<&'r HeaderMap> {
    type Error = std::convert::Infallible;

    #[inline]
    async fn from_head(request: &'r Request, _: &'s S) -> Result<Self, Self::Error> {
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
/// This extractor ignores its context and does not require `Send` or `Sync`.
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
impl<'r, 's, T: Header, S: ?Sized> FromRequestHead<'r, 's, S> for TypedHeader<T> {
    type Error = TypedHeaderError;

    async fn from_head(request: &'r Request, _: &'s S) -> Result<Self, Self::Error> {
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

/// Borrows an existing service from an explicitly supplied dependency root.
///
/// Uses [`Provide`] to project the exact type `T`, including unsized trait-object
/// views. This requires neither cloning nor thread-safe services. The result
/// borrows only the supplied context and does not retain the extractor's request borrow.
/// Acquisition and validation belong in custom service-aware extractors.
pub struct Dependency<'s, T: ?Sized>(pub &'s T);

impl<'r, 's, T: ?Sized, S: Provide<T> + ?Sized> FromRequestHead<'r, 's, S> for Dependency<'s, T> {
    type Error = std::convert::Infallible;

    #[inline]
    async fn from_head(_: &'r Request, context: &'s S) -> Result<Self, Self::Error> {
        Ok(Self(context.provide()))
    }
}

/// Extracts typed data from request metadata without consuming the body.
///
/// This trait is implemented by extractors that do **not** consume the body.
/// Extraction may await I/O, such as authentication or tenant lookup,
/// while borrowing the request immutably and preserving the body.
///
/// Built-in implementations include [`Query`], [`Path`], [`RawHeaders`], and [`Dependency`].
/// With the `cookies` feature, cookie jars are also available as head extractors.
/// JSON extraction consumes the body instead.
/// See [`FromRequestBody`] for body-consuming extractors.
///
/// `S` is an explicitly supplied context, defaulting to `()`. It may be a narrow
/// service, an unsized interface, or a root satisfying [`Provide`] bounds. The
/// context is borrowed for `'s`, independently of the request's `'r` lifetime.
/// Implementations can return values borrowing either input and can await I/O.
/// Stateless implementations can be generic over any `S` and ignore it. No
/// `Clone`, `Send`, `Sync`, or `'static` bounds are required by this contract.
///
/// [`super::RequestExt::extract_head`] supplies unit context;
/// [`super::RequestExt::extract_head_with`] supplies the caller's explicit context.
/// Context values are never installed in request extensions by extraction.
#[allow(async_fn_in_trait)]
pub trait FromRequestHead<'r, 's, S: ?Sized = ()>: Sized {
    /// The error type returned when extraction fails.
    type Error;

    /// Extracts the value while borrowing the request immutably. The body is preserved.
    async fn from_head(request: &'r Request, context: &'s S) -> Result<Self, Self::Error>;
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
/// `S` and the independent request and context lifetimes follow [`FromRequestHead`].
/// Outputs may borrow request metadata or context; data read from the separately
/// owned body must remain owned by the output. Extraction does not lend buffers
/// from a collected body. Implementations can await service access and body I/O
/// without `Clone`, `Send`, `Sync`, or `'static` bounds.
///
/// [`super::RequestExt::extract_body`] supplies unit context;
/// [`super::RequestExt::extract_body_with`] supplies the caller's explicit context.
#[allow(async_fn_in_trait)]
pub trait FromRequestBody<'r, 's, S: ?Sized = ()>: Sized {
    /// The error type returned when extraction fails.
    type Error;

    /// Extracts the value from the request body.
    ///
    /// The separately owned body is consumed by this call.
    /// The borrowed request retains its head and extensions throughout extraction.
    /// Trailers are available via the [`vakya::body::Collected`] result.
    async fn from_body(request: &'r Request, body: Body, context: &'s S) -> Result<Self, Self::Error>;
}

/// Errors produced when extracting a typed path parameter.
#[derive(Debug, thiserror::Error)]
pub enum ParamError {
    /// The router did not capture a parameter with this name.
    #[error("missing path parameter: {name}")]
    Missing {
        /// The parameter name that was requested.
        name: String,
    },
    /// The parameter value could not be deserialized into the target type.
    #[error("failed to deserialize path parameter {name}: {source}")]
    Deserialize {
        /// The parameter name being deserialized.
        name: String,
        /// The deserialization error.
        source: serde::de::value::Error,
    },
}
