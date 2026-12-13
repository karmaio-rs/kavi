//! HTTP messages, streaming bodies, typed extraction, and response construction.
//!
//! [`Request`] and [`Response`] use Kavi's canonical [`Body`]. Import
//! [`RequestExt`] alongside [`Request`] to access metadata, read typed input,
//! and run extractors. [`input`] holds the [`Input`](input::Input) structs
//! that the query string and the body are read into, and their errors.
//! [`extract`] contains extractor traits, values, and their typed errors;
//! [`response`] contains response types implementing [`IntoResponse`]. Streaming messages
//! use [`Body`]. With the `cookies` feature, request cookies are read and
//! response cookies are queued; register `middleware::cookies` so a
//! registered cookie processor emits that queue.
//! [`multipart`] provides streaming form uploads with typed errors and limits.
//! With the `typed-headers` feature, `extract::TypedHeader` decodes headers
//! using types from `typed_headers`.
//! [`middleware`] provides built-in HTTP request and response policies.
//!
//! [`IntoResponse`] converts a value into a response so a controller can
//! return a string, a status, or a JSON value.
//!
//! Extractors accept explicit options and can return borrowed metadata or
//! options. [`Request`] remains the standard HTTP request alias. Its extensions
//! store compatible metadata; worker-local values for a request belong in its
//! [`crate::context::Context`].
//! [`crate::Application`] captures origin metadata before middleware;
//! whoever accepts the connection supplies actual transport facts through [`crate::Application::http_service`].
//! [`trusted_proxies`](crate::http::middleware::trusted_proxies) explicitly establishes which forwarding peers are trusted.
//! Metadata is read through [`RequestExt`]; its storage type is internal.
//! Pass synthetic requests through Application for the same initialization.
//! Routing does not capture or validate origins.

pub mod body;
#[cfg(feature = "cookies")]
pub mod cookies;
pub mod extract;
pub mod input;
#[cfg(feature = "typed-headers")]
#[doc(inline)]
pub use headers as typed_headers;
mod accept;
pub(crate) mod conditional;
mod content_type;
mod metadata;
pub mod middleware;
pub mod multipart;
pub mod response;

mod query;
mod request;

pub use http::{Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, Version};
#[doc(no_inline)]
pub use http::{header, uri};

/// An HTTP request with Kavi's canonical streaming body.
pub type Request = http::Request<Body>;

/// An HTTP response with Kavi's canonical streaming body.
pub type Response = http::Response<Body>;

pub use http::request::{Builder as RequestBuilder, Parts as RequestParts};
pub use http::response::{Builder as ResponseBuilder, Parts as ResponseParts};

pub use crate::routing::RouteParams;
pub use body::Body;
pub use extract::Json;
pub use metadata::MetadataError;
pub(crate) use metadata::{RequestMetadata, apply_forwarded};
pub use request::{ConnectionInfo, Peer, RequestExt};
pub use response::{
    ClientGone, Created, Disposition, Download, Event, EventStream, File, Html, IntoResponse, JsonStream, NoContent,
    RangePolicy, Redirect, ResponseExt, Sender, Streamed, Text, WithParts,
};
/// A non-canonical reason phrase, set as a response extension.
///
/// Insert it into [`Response::extensions_mut`] to send, for example,
/// `HTTP/1.1 299 Custom Status` instead of the status code's canonical phrase.
pub use vakya::ext::ReasonPhrase;
pub use vakya::server::RequestContext;
