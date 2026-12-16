//! Response types and conversion into concrete HTTP responses.
//!
//! [`IntoResponse`] converts a value into a response, so a controller can
//! return a [`String`], a [`StatusCode`], a [`Json`] value, or any type the
//! application implements it for.
//!
//! The body types serve both directions: [`Json`], [`Text`], and [`Bytes`]
//! are also extractors. [`Text`] and [`Html`] select a media type for an
//! owned or streaming body, and [`Json`] serializes application data, with
//! [`Json::try_into_response`] exposing serialization failures. [`Created`]
//! responds with `201` and JSON. [`ResponseExt`] adjusts the status, headers,
//! and cookies of any response.
//! [`File`] streams a file with validators, conditional requests, and
//! byte ranges once the request is known. [`Redirect`] goes to a location, a
//! route, or back to the previous page.
//! [`Streamed`] and [`JsonStream`] send their bodies as they are produced,
//! from a stream or from an async closure's [`Sender`], and [`Download`]
//! offers generated content as a file. Server-sent events live in
//! [`crate::http::sse`].

pub(crate) mod channel;
mod file;
mod parts;
mod redirect;
pub(crate) mod streamed;

pub use channel::{ClientGone, Sender};
pub use file::{Disposition, File, RangePolicy};
pub use parts::{ResponseExt, WithParts};
pub use redirect::Redirect;
pub use streamed::{Download, JsonStream, Streamed};

pub use super::extract::{Bytes, Json, Text};

use std::{borrow::Cow, convert::Infallible};

use http::{
    HeaderValue, StatusCode,
    header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE},
};

use crate::{
    Error,
    http::{Body, Response},
};

/// The media type for a plain-text body.
const TEXT: &str = "text/plain; charset=utf-8";
/// The media type for an HTML body.
const HTML: &str = "text/html; charset=utf-8";
/// The media type for a JSON body.
const JSON: &str = "application/json";
/// The media type for an opaque binary body.
const BINARY: &str = "application/octet-stream";

/// Converts a value into an HTTP response.
///
/// Implement this for your own types to return them directly from a
/// controller. `Result<T, E>` also implements this trait when both branches
/// implement it. At the handler boundary, [`Self::into_outcome`] separates the
/// result: an [`Error`] goes to the application's [`crate::ErrorHandler`], and
/// any other value becomes a response. Outer middleware always receive a
/// concrete response. Application error types implementing this trait keep
/// their own rendering unless they override [`Self::into_outcome`].
///
/// A `(StatusCode, T)` overrides the converted response's status, except when
/// JSON serialization failed or the value is a [`File`]. A serialization
/// failure retains its 500 status, and a file retains the status it
/// computed from the request. Both keep their status through nested status tuples.
/// Overriding to a status that forbids content clears the body and framing
/// headers so the result stays valid on the wire.
///
/// ```rust
/// use kavi::http::{Response, response::IntoResponse};
///
/// struct Greeting(&'static str);
///
/// impl IntoResponse for Greeting {
///     fn into_response(self) -> Response {
///         self.0.into_response()
///     }
/// }
/// ```
///
/// A custom error need not implement `std::error::Error` or convert into
/// [`Error`]. It only needs to describe its HTTP response:
///
/// ```rust
/// use kavi::http::{IntoResponse, Json, Response, StatusCode};
///
/// enum LookupError { Missing }
///
/// impl IntoResponse for LookupError {
///     fn into_response(self) -> Response {
///         (StatusCode::NOT_FOUND, "user not found").into_response()
///     }
/// }
///
/// let result: Result<Json<u64>, LookupError> = Err(LookupError::Missing);
/// assert_eq!(result.into_response().status(), StatusCode::NOT_FOUND);
/// ```
pub trait IntoResponse {
    /// Converts this value into a complete response.
    fn into_response(self) -> Response;

    /// Converts this value at a handler boundary, separating framework failures.
    ///
    /// The default converts the value with [`Self::into_response`]. [`Error`]
    /// returns itself as `Err`, so the application's [`crate::ErrorHandler`]
    /// reports and renders it. An application error type can override this to
    /// return an [`Error`] and reach the same handler.
    ///
    /// # Errors
    /// Returns the failure the error handler should render.
    #[inline]
    fn into_outcome(self) -> Result<Response, Error>
    where
        Self: Sized,
    {
        Ok(self.into_response())
    }
}

impl<T: IntoResponse, E: IntoResponse> IntoResponse for Result<T, E> {
    /// Converts the selected branch without changing its status, headers, or body.
    #[inline]
    fn into_response(self) -> Response {
        match self {
            Ok(value) => value.into_response(),
            Err(error) => error.into_response(),
        }
    }

    /// Separates the selected branch, so an [`Error`] reaches the error handler.
    #[inline]
    fn into_outcome(self) -> Result<Response, Error> {
        match self {
            Ok(value) => value.into_outcome(),
            Err(error) => error.into_outcome(),
        }
    }
}

impl IntoResponse for Error {
    /// Renders a framework error using its default JSON representation.
    ///
    /// This bypasses the application's error handler and its registered
    /// statuses. Return the error from a handler to reach them instead.
    #[inline]
    fn into_response(self) -> Response {
        Error::into_response(self)
    }

    #[inline]
    fn into_outcome(self) -> Result<Response, Error> {
        Err(self)
    }
}

impl IntoResponse for Infallible {
    #[inline]
    fn into_response(self) -> Response {
        match self {}
    }
}

/// A response still waiting for the request, completed where a controller or
/// middleware returns it, or by the application as a fallback.
///
/// [`http::Extensions`] requires `Clone + Send + Sync`, which these meet; the
/// file sits behind a shared slot and is taken once.
#[derive(Clone)]
pub(crate) enum Pending {
    File(std::sync::Arc<std::sync::Mutex<Option<File>>>),
    Back(redirect::Back),
}

/// Completes a response that is waiting for the request, such as a [`File`]
/// or [`Redirect::back`].
///
/// Headers and extensions added to the placeholder, such as by
/// [`ResponseExt`], carry over to the completed response, replacing values of
/// the same names. So does the placeholder's status, unless the completed
/// response computed its own, as a [`File`] does. Other responses pass through
/// unchanged.
///
/// # Errors
/// Returns the failure of the outcome, or of completing it, such as a missing file.
pub(crate) async fn complete(
    outcome: Result<Response, Error>,
    request: &crate::http::Request,
) -> Result<Response, Error> {
    let mut response = outcome?;
    #[cfg(feature = "session")]
    crate::session::flash::complete(&mut response)?;
    let Some(pending) = response.extensions_mut().remove::<Pending>() else {
        return Ok(response);
    };
    let completed = match pending {
        Pending::File(slot) => {
            let file = file::take(&slot).ok_or_else(|| Error::internal(Completed))?;
            file.complete(request).await?
        }
        Pending::Back(back) => back.complete(request)?,
    };
    Ok(merge(response, completed))
}

/// Carries a placeholder's status, headers, and extensions over to its completed response.
///
/// The status carries over only when the completed response didn't fix its
/// own, so `Redirect::back().with_status(303)` keeps the `303`.
fn merge(placeholder: Response, mut completed: Response) -> Response {
    let (parts, _) = placeholder.into_parts();
    if completed.extensions().get::<StatusFixed>().is_none() {
        *completed.status_mut() = parts.status;
    }
    let headers = completed.headers_mut();
    for name in parts.headers.keys() {
        headers.remove(name);
    }
    for (name, value) in &parts.headers {
        headers.append(name.clone(), value.clone());
    }
    completed.extensions_mut().extend(parts.extensions);
    completed
}

/// A pending file response that was already completed once.
#[derive(Debug, thiserror::Error)]
#[error("the pending file response was already completed")]
struct Completed;

/// Why a response was built with an invalid part, such as a malformed media
/// type, kept until the response is returned.
///
/// It is `Send + Sync` so that responses waiting in extensions, such as a
/// [`File`], can hold it.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Invalid(pub(crate) Cow<'static, str>);

/// Parses a media type given to a response, such as `"text/csv"`.
pub(crate) fn parse_media_type(text: &str) -> Result<mime::Mime, Invalid> {
    text.parse()
        .map_err(|error| Invalid(format!("`{text}` isn't a valid media type: {error}").into()))
}

/// Converts a value given to a response into a header value named `name`.
pub(crate) fn header_value<V: TryInto<HeaderValue>>(value: V, name: &str) -> Result<HeaderValue, Invalid> {
    value
        .try_into()
        .map_err(|_| Invalid(format!("the `{name}` value isn't a valid header value").into()))
}

/// Keeps a failed conversion from being relabeled by a surrounding status tuple.
#[derive(Clone, Copy, Debug)]
struct ConversionFailure;

/// Keeps a computed status from being relabeled by a surrounding status tuple.
///
/// [`File`] always inserts this marker, so its request-derived status
/// stays authoritative even when wrapped in `(StatusCode, T)`.
#[derive(Clone, Copy, Debug)]
pub(super) struct StatusFixed;

/// An HTML response with `text/html; charset=utf-8` and a 200 status.
///
/// Pass already-rendered HTML as any owned or streaming body implementing
/// `Into<Body>`. This type does not render templates or escape HTML.
///
/// ```rust
/// use kavi::http::{Html, IntoResponse, header};
///
/// let response = Html("<h1>Hello</h1>").into_response();
/// assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
/// ```
#[derive(Clone, Debug)]
pub struct Html<B = String>(pub B);

/// A `201 Created` response with a JSON body.
///
/// Attach the new resource's URL with
/// [`with_header`](ResponseExt::with_header):
///
/// ```rust
/// use kavi::http::{Created, IntoResponse, ResponseExt, StatusCode, header};
///
/// let response = Created(vec![1, 2, 3]).with_header(header::LOCATION, "/posts/42").into_response();
/// assert_eq!(response.status(), StatusCode::CREATED);
/// ```
#[derive(Clone, Debug)]
pub struct Created<T>(pub T);

impl<T: serde::Serialize> Json<T> {
    /// Serializes the value into an owned response body.
    ///
    /// [`IntoResponse`] renders a serialization failure as a generic 500,
    /// which status tuples preserve. Use this to inspect or report the error
    /// locally instead.
    ///
    /// # Errors
    /// Returns an internal framework error retaining the [`serde_json::Error`]
    /// source when serialization fails.
    pub fn try_into_response(self) -> Result<Response, Error> {
        let bytes = serde_json::to_vec(&self.0).map_err(Error::internal)?;
        Ok(with_content_type(Body::from(bytes), JSON))
    }
}

/// A response with no content.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoContent;

fn with_content_type(body: Body, content_type: &'static str) -> Response {
    build(body, StatusCode::OK, Some(content_type))
}

fn build(body: Body, status: StatusCode, content_type: Option<&'static str>) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    if let Some(content_type) = content_type {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    }
    strip_forbidden_content_type(&mut response);
    response
}

/// Removes a content type from statuses that must not carry one.
///
/// RFC 9110 forbids a `Content-Type` on informational and `204` responses.
/// `205` and `304` are treated the same way
fn strip_forbidden_content_type(response: &mut Response) {
    if forbids_content_type(response.status()) {
        response.headers_mut().remove(CONTENT_TYPE);
    }
}

/// Returns whether a status forbids a content type.
///
/// RFC 9110 forbids a `Content-Type` on informational and `204` responses.
/// `205` and `304` are treated the same way
pub(crate) fn forbids_content_type(status: StatusCode) -> bool {
    status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::RESET_CONTENT
        || status == StatusCode::NOT_MODIFIED
}

impl IntoResponse for Response {
    #[inline]
    fn into_response(self) -> Response {
        self
    }
}

impl IntoResponse for String {
    #[inline]
    fn into_response(self) -> Response {
        Text(self).into_response()
    }
}

impl IntoResponse for Cow<'static, str> {
    #[inline]
    fn into_response(self) -> Response {
        match self {
            Cow::Borrowed(value) => Text(value).into_response(),
            Cow::Owned(value) => Text(value).into_response(),
        }
    }
}

impl IntoResponse for &'static str {
    #[inline]
    fn into_response(self) -> Response {
        Text(self).into_response()
    }
}

impl IntoResponse for bytes::Bytes {
    #[inline]
    fn into_response(self) -> Response {
        with_content_type(self.into(), BINARY)
    }
}

impl IntoResponse for Vec<u8> {
    #[inline]
    fn into_response(self) -> Response {
        with_content_type(self.into(), BINARY)
    }
}

impl IntoResponse for Bytes {
    #[inline]
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

impl IntoResponse for Body {
    /// Returns the body unchanged and sets no content type.
    #[inline]
    fn into_response(self) -> Response {
        Response::new(self)
    }
}

impl IntoResponse for () {
    #[inline]
    fn into_response(self) -> Response {
        build(Body::empty(), StatusCode::OK, Some(HTML))
    }
}

impl IntoResponse for StatusCode {
    #[inline]
    fn into_response(self) -> Response {
        build(Body::empty(), self, Some(HTML))
    }
}

impl IntoResponse for NoContent {
    #[inline]
    fn into_response(self) -> Response {
        build(Body::empty(), StatusCode::NO_CONTENT, Some(HTML))
    }
}

impl<B: Into<Body>> IntoResponse for Text<B> {
    #[inline]
    fn into_response(self) -> Response {
        with_content_type(self.0.into(), TEXT)
    }
}

impl<B: Into<Body>> IntoResponse for Html<B> {
    #[inline]
    fn into_response(self) -> Response {
        with_content_type(self.0.into(), HTML)
    }
}

impl<T: serde::Serialize> IntoResponse for Created<T> {
    #[inline]
    fn into_response(self) -> Response {
        (StatusCode::CREATED, Json(self.0)).into_response()
    }
}

impl<T: serde::Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        match self.try_into_response() {
            Ok(response) => response,
            Err(error) => {
                let mut response = error.into_response();
                response.extensions_mut().insert(ConversionFailure);
                response
            }
        }
    }
}

impl<T: IntoResponse> IntoResponse for (StatusCode, T) {
    #[inline]
    fn into_response(self) -> Response {
        let (status, value) = self;
        override_status(value.into_response(), status)
    }

    #[inline]
    fn into_outcome(self) -> Result<Response, Error> {
        let (status, value) = self;
        Ok(override_status(value.into_outcome()?, status))
    }
}

/// Relabels a converted response's status, unless the status is fixed.
pub(super) fn override_status(mut response: Response, status: StatusCode) -> Response {
    let status_fixed = response.extensions().get::<StatusFixed>().is_some();
    if response.extensions().get::<ConversionFailure>().is_none() && !status_fixed {
        *response.status_mut() = status;
    }
    strip_forbidden_content_type(&mut response);
    if !status_fixed && forbids_content_type(response.status()) {
        *response.body_mut() = Body::empty();
        let headers = response.headers_mut();
        headers.remove(CONTENT_LENGTH);
        headers.remove(CONTENT_RANGE);
        headers.remove(ACCEPT_RANGES);
    }
    response
}
