use std::{error::Error as StdError, fmt, io, panic::Location, rc::Rc};

use http::{
    HeaderName, HeaderValue, StatusCode,
    header::{ALLOW, CONTENT_TYPE},
};
use vakya::body::CollectError;

use crate::http::{
    Body, MetadataError, Response,
    body::BodyLimitExceeded,
    extract::{ParamError, ParamsError},
    input::{InputError, InvalidInput},
    multipart::MultipartError,
    response::forbids_content_type,
};

#[cfg(feature = "typed-headers")]
use crate::http::extract::TypedHeaderError;

/// A failure with an HTTP status, response headers, and an optional typed source.
///
/// Any type implementing [`std::error::Error`] converts into `Error`, so `?`
/// propagates foreign failures from a handler returning `Result<T, Error>`.
/// The conversion records the caller's location for reports. Framework
/// failures, such as a malformed JSON body, carry their own status. Other
/// sources respond with `500 Internal Server Error` unless the application maps
/// their type with [`ErrorConfig::status`](crate::error::ErrorConfig::status) or
/// [`ErrorConfig::map`](crate::error::ErrorConfig::map). A status chosen explicitly
/// with a constructor such as [`Self::with_status`] is never replaced.
///
/// A returned `Error` reaches the application's [`crate::error::ErrorHandler`], which
/// decides whether to report it and renders it. Middleware then receive that
/// rendered response. The default rendering is a JSON body with a `message`
/// field. The explicit public message is rendered at any status. Without one,
/// client errors expose the source's display text; server errors use the status
/// reason. Statuses without content produce an empty response.
///
/// Context added with [`Self::context`] or [`crate::ErrorContext`] describes
/// what the application was doing. It appears in reports and in this type's
/// `Display` output, never in the rendered response.
///
/// `Error` does not implement [`std::error::Error`] itself, because the blanket
/// conversion would otherwise include a conversion from `Error` into itself.
/// Inspect its causes with [`Self::source`] and [`Self::chain`]. Sources need
/// not be `Send` or `Sync`, matching Karmaio's local execution model.
///
/// Cloning is cheap: the clone shares the source with the original, so both
/// report the same cause and match the same status mappings.
#[derive(Clone)]
pub struct Error {
    status: Status,
    /// A client-facing message. It is rendered for every status.
    message: Option<Box<str>>,
    source: Option<Rc<dyn StdError + 'static>>,
    headers: Box<http::HeaderMap>,
    /// Developer-facing descriptions, oldest first.
    context: Vec<Box<str>>,
    location: Option<&'static Location<'static>>,
    /// The source's type name, for reports.
    source_type: Option<&'static str>,
}

/// How an error's status was determined.
#[derive(Clone, Copy, Debug)]
enum Status {
    /// Chosen explicitly. Registered mappings never replace it.
    Given(StatusCode),
    /// Recognized from a framework source. A registered mapping may replace it.
    Inferred(StatusCode),
    /// Not yet known. Registered mappings resolve it, otherwise it is a 500.
    Unresolved,
}

/// The body rendered for an unhandled error.
#[derive(serde::Serialize)]
struct ErrorBody<'a> {
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    errors: Option<&'a InvalidInput>,
}

impl Error {
    #[track_caller]
    fn new(status: Status, message: Option<Box<str>>, source: Option<Rc<dyn StdError + 'static>>) -> Self {
        Self {
            status,
            message,
            source,
            headers: Box::default(),
            context: Vec::new(),
            location: Some(Location::caller()),
            source_type: None,
        }
    }

    /// Wraps a typed source, remembering its type name for reports.
    #[track_caller]
    fn sourced<E: StdError + 'static>(status: Status, message: Option<Box<str>>, source: E) -> Self {
        let mut error = Self::new(status, message, Some(Rc::new(source)));
        error.source_type = Some(std::any::type_name::<E>());
        error
    }

    /// Creates an intentional HTTP failure without an underlying source.
    ///
    /// The supplied status is retained as-is when converted to a response.
    #[inline]
    #[track_caller]
    pub fn status(status: StatusCode) -> Self {
        Self::new(Status::Given(status), None, None)
    }

    /// Creates an intentional HTTP failure with a client-facing message.
    ///
    /// The message is rendered for every status, so it must not contain
    /// information the client should not receive.
    #[inline]
    #[track_caller]
    pub fn message(status: StatusCode, message: impl Into<String>) -> Self {
        Self::new(Status::Given(status), Some(message.into().into_boxed_str()), None)
    }

    /// Wraps an internal failure with a 500 status and retains its typed source.
    ///
    /// The status is explicit, so registered status mappings do not apply.
    /// Use `?` or [`From`] to let them apply instead.
    #[inline]
    #[track_caller]
    pub fn internal<E: StdError + 'static>(source: E) -> Self {
        Self::with_status(StatusCode::INTERNAL_SERVER_ERROR, source)
    }

    /// Retains a typed source with an explicitly chosen HTTP status.
    #[inline]
    #[track_caller]
    pub fn with_status<E: StdError + 'static>(status: StatusCode, source: E) -> Self {
        Self::sourced(Status::Given(status), None, source)
    }

    /// Retains a typed source and a client-facing message.
    #[inline]
    #[track_caller]
    pub fn with_message<E: StdError + 'static>(status: StatusCode, message: impl Into<String>, source: E) -> Self {
        Self::sourced(Status::Given(status), Some(message.into().into_boxed_str()), source)
    }

    /// Creates a `404 Not Found` failure.
    #[inline]
    #[track_caller]
    pub fn not_found() -> Self {
        Self::status(StatusCode::NOT_FOUND)
    }

    /// Creates a `400 Bad Request` failure with a client-facing message.
    #[inline]
    #[track_caller]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::message(StatusCode::BAD_REQUEST, message)
    }

    /// Creates a `401 Unauthorized` failure.
    ///
    /// Add a `WWW-Authenticate` header through [`Self::with_header`] to
    /// describe the expected credentials.
    #[inline]
    #[track_caller]
    pub fn unauthorized() -> Self {
        Self::status(StatusCode::UNAUTHORIZED)
    }

    /// Creates a `403 Forbidden` failure.
    #[inline]
    #[track_caller]
    pub fn forbidden() -> Self {
        Self::status(StatusCode::FORBIDDEN)
    }

    /// Creates a `409 Conflict` failure with a client-facing message.
    #[inline]
    #[track_caller]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::message(StatusCode::CONFLICT, message)
    }

    /// Creates a `422 Unprocessable Entity` failure with a client-facing message.
    #[inline]
    #[track_caller]
    pub fn unprocessable(message: impl Into<String>) -> Self {
        Self::message(StatusCode::UNPROCESSABLE_ENTITY, message)
    }

    /// Creates a `429 Too Many Requests` failure.
    ///
    /// Add a `Retry-After` header through [`Self::with_header`] to describe
    /// when the client may retry.
    #[inline]
    #[track_caller]
    pub fn too_many_requests() -> Self {
        Self::status(StatusCode::TOO_MANY_REQUESTS)
    }

    /// Creates a `405 Method Not Allowed` failure listing the allowed methods.
    ///
    /// The list is published in the `Allow` header.
    #[track_caller]
    pub fn method_not_allowed(allowed: impl IntoIterator<Item = crate::http::Method>) -> Self {
        let methods = allowed
            .into_iter()
            .map(|method| method.as_str().to_owned())
            .collect::<Vec<_>>()
            .join(", ");
        let mut error = Self::status(StatusCode::METHOD_NOT_ALLOWED);
        if let Ok(value) = HeaderValue::from_str(&methods) {
            error.headers_mut().insert(ALLOW, value);
        }
        error
    }

    /// Adds a developer-facing description of what was being attempted.
    ///
    /// Context appears in reports and in `Display` output, most recent first.
    /// It is never rendered to the client, so it may name identifiers or
    /// tenants. The status, source, and location are unchanged.
    #[must_use]
    pub fn context(mut self, context: impl fmt::Display) -> Self {
        self.context.push(context.to_string().into_boxed_str());
        self
    }

    /// Returns the added context, most recent first.
    pub fn contexts(&self) -> impl Iterator<Item = &str> {
        self.context.iter().rev().map(AsRef::as_ref)
    }

    /// Adds a response header, such as `Retry-After`, replacing any previous value.
    #[must_use]
    pub fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    /// Borrows headers retained for response conversion.
    pub fn headers(&self) -> &http::HeaderMap {
        &self.headers
    }

    /// Mutates headers such as `WWW-Authenticate` or `Retry-After`.
    pub fn headers_mut(&mut self) -> &mut http::HeaderMap {
        &mut self.headers
    }

    /// Returns the HTTP status assigned to this failure.
    ///
    /// Before the application resolves registered mappings, a source of an
    /// unrecognized type reports `500 Internal Server Error`. The error handler
    /// always receives the resolved status.
    #[inline]
    pub fn status_code(&self) -> StatusCode {
        match self.status {
            Status::Given(status) | Status::Inferred(status) => status,
            Status::Unresolved => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Returns the client-facing message, when one was assigned.
    ///
    /// A failure without an explicit message renders the source's display
    /// text for a client error, and the canonical reason for any other status.
    #[inline]
    pub fn public_message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// Returns where this error was created or converted, when known.
    #[inline]
    pub fn location(&self) -> Option<&'static Location<'static>> {
        self.location
    }

    /// Returns the type name of the wrapped source, such as `std::io::error::Error`.
    ///
    /// It is `None` for a failure built without a source.
    #[inline]
    pub fn source_type(&self) -> Option<&'static str> {
        self.source_type
    }

    /// Returns the immediately wrapped source.
    #[inline]
    pub fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source.as_deref()
    }

    /// Iterates the wrapped source and each of its causes in order.
    pub fn chain(&self) -> impl Iterator<Item = &(dyn StdError + 'static)> {
        std::iter::successors(self.source(), |&error| error.source())
    }

    /// Returns the immediately wrapped source if it has the requested type.
    ///
    /// This does not search deeper entries in the source chain; use
    /// [`Self::chain`] for that.
    #[inline]
    pub fn downcast_ref<E: StdError + 'static>(&self) -> Option<&E> {
        self.source.as_deref()?.downcast_ref()
    }

    /// Applies a registered status when none was chosen explicitly.
    ///
    /// `mapped` returns the status registered for one error in the chain. The
    /// first cause with a registered status wins; otherwise a framework cause
    /// deeper in the chain supplies its status.
    pub(crate) fn resolve_status(&mut self, mapped: impl Fn(&(dyn StdError + 'static)) -> Option<StatusCode>) {
        if matches!(self.status, Status::Given(_)) {
            return;
        }
        let registered = self.chain().find_map(&mapped);
        if let Some(status) = registered {
            self.status = Status::Given(status);
            return;
        }
        if matches!(self.status, Status::Unresolved) {
            let inferred = self.chain().find_map(framework_status);
            if let Some(status) = inferred {
                self.status = Status::Inferred(status);
            }
        }
    }

    /// Explicitly renders this failure as a response with its HTTP status.
    ///
    /// The body is a JSON object with a single `message` field. Returning an
    /// `Error` from a handler is usually better, because it reaches the
    /// application's error handler. Call this where the failure is handled
    /// and its rendering is final.
    #[inline]
    pub fn into_response(self) -> Response {
        self.to_response()
    }

    /// Renders this failure as a response with its HTTP status.
    ///
    /// The body is a JSON object with a `message` field. The message is
    /// the explicit public message when one was assigned, otherwise the
    /// source's display text for a client error, otherwise the canonical
    /// reason for the status. A client error caused by
    /// [`InvalidInput`] also lists its messages by field under `errors`. A
    /// server error never exposes its source, and context is never rendered.
    pub fn to_response(&self) -> Response {
        let status = self.status_code();
        let mut response = Response::new(Body::empty());
        *response.status_mut() = status;
        *response.headers_mut() = self.headers.as_ref().clone();
        if !forbids_content_type(status) {
            let message = self.resolve_message();
            let errors = status
                .is_client_error()
                .then(|| self.chain().find_map(|error| error.downcast_ref::<InvalidInput>()))
                .flatten();
            let body = serde_json::to_string(&ErrorBody {
                message: &message,
                errors,
            })
            .unwrap_or_else(|_| String::from("{\"message\":\"Internal Server Error\"}"));
            *response.body_mut() = Body::from(body);
            if !response.headers().contains_key(CONTENT_TYPE) {
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            }
        }
        response
    }

    /// Resolves the client-facing text for this failure.
    fn resolve_message(&self) -> String {
        if let Some(message) = &self.message {
            return message.to_string();
        }
        let status = self.status_code();
        // A client error is actionable, so its source explains what was wrong.
        // A server error must never expose an internal source.
        if status.is_client_error()
            && let Some(source) = &self.source
        {
            return source.to_string();
        }
        status.canonical_reason().unwrap_or("Error").to_string()
    }
}

/// Shows the context, most recent first, followed by the public message, the
/// source, or the status reason. This text is for logs, not for clients.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for context in self.contexts() {
            write!(f, "{context}: ")?;
        }
        match (&self.message, &self.source) {
            (_, Some(source)) => write!(f, "{source}"),
            (Some(message), None) => f.write_str(message),
            (None, None) => f.write_str(self.status_code().canonical_reason().unwrap_or("Error")),
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("status", &self.status_code())
            .field("message", &self.message)
            .field("context", &self.context)
            .field("location", &self.location)
            .field("source", &self.source)
            .finish()
    }
}

/// Converts any standard error, so `?` works on foreign failures.
///
/// Framework failures keep their documented status. Other sources stay
/// unresolved until the application applies its registered mappings, and
/// respond with `500 Internal Server Error` when none matches.
impl<E: StdError + 'static> From<E> for Error {
    #[track_caller]
    fn from(source: E) -> Self {
        let status = framework_status(&source).map_or(Status::Unresolved, Status::Inferred);
        Self::sourced(status, None, source)
    }
}

/// Adds context to a failed result while converting it into [`Error`].
///
/// Implemented for any `Result` whose error is an [`Error`] or a standard
/// error. Context is developer-facing: it appears in reports and logs, never
/// in the rendered response. A converted error records the caller's location.
///
/// ```rust
/// use kavi::{Error, ErrorContext};
///
/// fn read_license() -> Result<String, Error> {
///     std::fs::read_to_string("license.txt").context("the license can't be read")
/// }
/// ```
pub trait ErrorContext<T>: sealed::Sealed {
    /// Wraps a failure with a description of what was being attempted.
    ///
    /// # Errors
    /// Returns the converted failure with the added context.
    fn context<C: fmt::Display>(self, context: C) -> Result<T, Error>;

    /// Wraps a failure with a lazily built description.
    ///
    /// # Errors
    /// Returns the converted failure with the added context.
    fn with_context<C: fmt::Display, F: FnOnce() -> C>(self, context: F) -> Result<T, Error>;
}

impl<T, E: sealed::IntoError> ErrorContext<T> for Result<T, E> {
    #[track_caller]
    fn context<C: fmt::Display>(self, context: C) -> Result<T, Error> {
        match self {
            Ok(value) => Ok(value),
            Err(error) => Err(error.into_error().context(context)),
        }
    }

    #[track_caller]
    fn with_context<C: fmt::Display, F: FnOnce() -> C>(self, context: F) -> Result<T, Error> {
        match self {
            Ok(value) => Ok(value),
            Err(error) => Err(error.into_error().context(context())),
        }
    }
}

/// Turns an absent value into an HTTP failure.
///
/// ```rust
/// use kavi::{Error, OrAbort};
/// use kavi::http::StatusCode;
///
/// fn find(id: u64) -> Result<&'static str, Error> {
///     let name = (id == 1).then_some("Ada").or_abort(StatusCode::NOT_FOUND)?;
///     Ok(name)
/// }
/// ```
pub trait OrAbort<T>: sealed::Sealed {
    /// Returns the value, or a failure with the given status.
    ///
    /// # Errors
    /// Returns [`Error::status`] when the value is absent.
    fn or_abort(self, status: StatusCode) -> Result<T, Error>;

    /// Returns the value, or a `404 Not Found` failure.
    ///
    /// # Errors
    /// Returns [`Error::not_found`] when the value is absent.
    fn or_not_found(self) -> Result<T, Error>;
}

impl<T> OrAbort<T> for Option<T> {
    #[inline]
    #[track_caller]
    fn or_abort(self, status: StatusCode) -> Result<T, Error> {
        match self {
            Some(value) => Ok(value),
            None => Err(Error::status(status)),
        }
    }

    #[inline]
    #[track_caller]
    fn or_not_found(self) -> Result<T, Error> {
        self.or_abort(StatusCode::NOT_FOUND)
    }
}

/// Returns early with an HTTP failure.
///
/// `abort!(status)` returns [`Error::status`]. `abort!(status, "format", args..)`
/// returns [`Error::message`] with a formatted client-facing message. The
/// failure converts into the enclosing function's error type with `Into`.
///
/// ```rust
/// use kavi::{Error, abort};
/// use kavi::http::StatusCode;
///
/// fn rename(taken: bool, name: &str) -> Result<(), Error> {
///     if taken {
///         abort!(StatusCode::CONFLICT, "The name `{name}` is taken.");
///     }
///     Ok(())
/// }
/// ```
#[macro_export]
macro_rules! abort {
    ($status:expr $(,)?) => {
        return ::core::result::Result::Err(::core::convert::Into::into($crate::Error::status($status)))
    };
    ($status:expr, $($message:tt)+) => {
        return ::core::result::Result::Err(::core::convert::Into::into($crate::Error::message(
            $status,
            ::std::format!($($message)+),
        )))
    };
}

mod sealed {
    use super::{Error, StdError};

    pub trait Sealed {}

    impl<T, E> Sealed for Result<T, E> {}
    impl<T> Sealed for Option<T> {}

    /// Converts either an [`Error`] or a standard error, keeping the caller's location.
    pub trait IntoError {
        fn into_error(self) -> Error;
    }

    impl IntoError for Error {
        #[inline]
        fn into_error(self) -> Error {
            self
        }
    }

    impl<E: StdError + 'static> IntoError for E {
        #[inline]
        #[track_caller]
        fn into_error(self) -> Error {
            Error::from(self)
        }
    }
}

/// The documented status of a framework failure, recognized by its type.
pub(crate) fn framework_status(error: &(dyn StdError + 'static)) -> Option<StatusCode> {
    if error.is::<InvalidInput>() {
        return Some(StatusCode::UNPROCESSABLE_ENTITY);
    }
    if let Some(error) = error.downcast_ref::<InputError>() {
        return Some(input_status(error));
    }
    if let Some(error) = error.downcast_ref::<MultipartError>() {
        return Some(multipart_status(error));
    }
    if let Some(error) = error.downcast_ref::<ParamsError>() {
        return Some(match error {
            ParamsError::Invalid { .. } => StatusCode::NOT_FOUND,
            ParamsError::Unrouted | ParamsError::Mismatch { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        });
    }
    if let Some(error) = error.downcast_ref::<ParamError>() {
        return Some(match error {
            ParamError::Invalid { .. } => StatusCode::NOT_FOUND,
            ParamError::Missing { .. } | ParamError::Mismatch { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        });
    }
    if error.is::<MetadataError>() {
        return Some(StatusCode::BAD_REQUEST);
    }
    #[cfg(feature = "typed-headers")]
    if error.is::<TypedHeaderError>() {
        return Some(StatusCode::BAD_REQUEST);
    }
    #[cfg(feature = "session")]
    if error.is::<crate::http::session::TokenMismatch>() {
        return Some(StatusCode::FORBIDDEN);
    }
    if let Some(error) = error.downcast_ref::<CollectError<vakya::error::Error>>() {
        return Some(collection_status(error));
    }
    if error.is::<BodyLimitExceeded>() || error.is::<vakya::error::Error>() || error.is::<io::Error>() {
        // A transport or I/O failure is a server error unless a body limit caused it.
        return body_limit_source(error).then_some(StatusCode::PAYLOAD_TOO_LARGE);
    }
    None
}

// Body sources may be custom producers or transport failures. Keep their default
// conservative until the application/server boundary defines transport policy.
fn collection_status(source: &CollectError<vakya::error::Error>) -> StatusCode {
    match source {
        CollectError::LimitExceeded { .. } => StatusCode::PAYLOAD_TOO_LARGE,
        CollectError::Body(error) if body_limit_source(error) => StatusCode::PAYLOAD_TOO_LARGE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn input_status(source: &InputError) -> StatusCode {
    match source {
        InputError::UnsupportedType { .. } => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        InputError::Json(_) | InputError::MalformedKey(_) | InputError::NotUtf8 => StatusCode::BAD_REQUEST,
        InputError::TooManyFields { .. }
        | InputError::TooManyFiles { .. }
        | InputError::TooMuchText { .. }
        | InputError::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        InputError::Read(error) => collection_status(error),
        InputError::Multipart(error) => multipart_status(error),
        InputError::Upload(_) | InputError::Unavailable(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn multipart_status(source: &MultipartError) -> StatusCode {
    if body_limit_source(source) {
        return StatusCode::PAYLOAD_TOO_LARGE;
    }
    match source {
        MultipartError::NoMultipart | MultipartError::DecodeContentType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
        MultipartError::FieldSizeExceeded { .. }
        | MultipartError::PreambleSizeExceeded { .. }
        | MultipartError::HeadersSizeExceeded { .. }
        | MultipartError::BoundaryPaddingSizeExceeded { .. }
        | MultipartError::FieldCountExceeded { .. }
        | MultipartError::ReadHeaderFailed(httparse::Error::TooManyHeaders) => StatusCode::PAYLOAD_TOO_LARGE,
        MultipartError::StreamReadFailed(_) | MultipartError::Write(_) | MultipartError::Terminated => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        _ => StatusCode::BAD_REQUEST,
    }
}

fn body_limit_source(error: &(dyn StdError + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.is::<BodyLimitExceeded>() {
            return true;
        }
        current = match error.downcast_ref::<io::Error>().and_then(io::Error::get_ref) {
            Some(inner) => Some(inner as &(dyn StdError + 'static)),
            None => error.source(),
        };
    }
    false
}
