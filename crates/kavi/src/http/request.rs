use http::uri::Scheme;
use serde::de::DeserializeOwned;
use std::net::{IpAddr, SocketAddr};

use std::rc::Rc;

use crate::{Error, context, dispatch::Controller, routing::RouteModel};

use super::{
    Request, Uri,
    extract::{FromRequestBody, FromRequestHead, ParamError, ParamsError, QueryError},
    metadata::RequestMetadata,
};

#[cfg(feature = "cookies")]
use super::cookies::{CookieError, CookieJar, Processor};

/// Transport-level connection metadata.
///
/// Whoever accepts a connection supplies it once per connection, usually
/// through [`crate::Application::http_service`], and the application keeps it
/// in [`http::Extensions`]. Proxy metadata never changes these transport facts.
/// Read it through [`RequestExt`] methods. The `scheme` must describe the actual
/// transport (`https` only when this process terminated TLS), never a request
/// URI or a forwarding header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionInfo {
    /// The remote end of the connection.
    pub remote: Peer,
    /// The local end of the connection.
    pub local: Peer,
    /// The actual transport's scheme, independent of proxy headers.
    pub scheme: Scheme,
}

impl ConnectionInfo {
    /// Describes a connection with explicit peers and transport scheme.
    #[inline]
    pub fn new(remote: Peer, local: Peer, scheme: Scheme) -> Self {
        Self { remote, local, scheme }
    }

    /// Describes a plaintext TCP connection.
    #[inline]
    pub fn tcp(remote: SocketAddr, local: SocketAddr) -> Self {
        Self::new(Peer::Tcp(remote), Peer::Tcp(local), Scheme::HTTP)
    }

    /// Describes a plaintext connection over a Unix domain socket.
    #[inline]
    pub fn unix() -> Self {
        Self::new(Peer::Unix, Peer::Unix, Scheme::HTTP)
    }

    /// Describes an in-process connection, such as a test harness or a pipe.
    #[inline]
    pub fn memory() -> Self {
        Self::new(Peer::Memory, Peer::Memory, Scheme::HTTP)
    }
}

/// One end of a connection.
///
/// Only TCP ends have socket addresses. A peer without an IP address is never
/// trusted by IP-based proxy policies, so forwarding headers from it are
/// ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Peer {
    /// A TCP socket address.
    Tcp(SocketAddr),
    /// A Unix domain socket.
    Unix,
    /// An in-process transport with no address.
    Memory,
}

impl Peer {
    /// Returns the socket address of a TCP peer.
    #[inline]
    pub fn socket_addr(&self) -> Option<&SocketAddr> {
        match self {
            Self::Tcp(address) => Some(address),
            Self::Unix | Self::Memory => None,
        }
    }

    /// Returns the IP address of a TCP peer.
    #[inline]
    pub fn ip(&self) -> Option<IpAddr> {
        self.socket_addr().map(SocketAddr::ip)
    }
}

/// Request-specific metadata and extraction helpers for the standard HTTP request.
///
/// Import this trait alongside [`Request`] to access connection and routing metadata, parse query parameters, and run extractors.
/// Extraction can receive separate explicit options. HTTP extensions
/// remain the request-local metadata store and retain their upstream insertion
/// bounds. Worker-local values for the request belong in its
/// [`crate::context::Context`], which needs neither `Send` nor `Clone`.
/// [`crate::Application`] captures origin metadata before rewriting, including
/// synthetic requests. Effective metadata storage remains internal.
#[allow(async_fn_in_trait)]
pub trait RequestExt {
    /// Returns the remote TCP peer's socket address, if known.
    ///
    /// Unix-socket and in-memory connections have no socket address.
    fn remote_addr(&self) -> Option<&SocketAddr>;

    /// Returns the local TCP socket address, if known.
    fn local_addr(&self) -> Option<&SocketAddr>;

    /// Returns the effective scheme, honoring explicitly trusted captured metadata.
    ///
    /// Before capture, uses the target's scheme or the actual transport scheme.
    /// Forwarding headers alone never affect this result.
    fn scheme(&self) -> Option<&Scheme>;

    /// Returns the actual transport's scheme without proxy overrides.
    fn transport_scheme(&self) -> Option<&Scheme>;

    /// Returns the effective authority from captured metadata, or the target URI.
    fn authority(&self) -> Option<&http::uri::Authority>;

    /// Returns the original target captured before rewriting, or the current URI if uncaptured.
    fn original_uri(&self) -> &Uri;

    /// Returns the effective client IP, or the actual socket peer when uncaptured.
    fn client_ip(&self) -> Option<IpAddr>;

    /// Returns the captured HTTP(S) origin, if scheme and authority are both known.
    fn origin(&self) -> Option<Uri>;

    /// Deserializes a captured path parameter of the request's route by name.
    ///
    /// The route is read from the current [`crate::context::Context`]; see
    /// [`crate::context::Context::route`] for the route's other details.
    /// Values remain those recognized from the original URI, even after URI
    /// changes.
    ///
    /// # Errors
    /// Returns [`ParamError::Missing`] for an absent parameter or an unrouted
    /// request, [`ParamError::Invalid`], a `404`, when the value doesn't parse,
    /// or [`ParamError::Mismatch`] when `T` can't hold one value.
    fn param<T: DeserializeOwned>(&self, name: &str) -> Result<T, ParamError>;

    /// Deserializes all of the route's parameters into `T`, as the
    /// [`super::extract::Params`] extractor does.
    ///
    /// For a controller with `#[controller(params = T)]`, this reads its
    /// parameter struct: `let ShowPost { post } = request.params()?;`.
    ///
    /// # Errors
    /// Returns [`ParamsError::Invalid`], a `404`, when a value doesn't parse,
    /// and [`ParamsError::Mismatch`] or [`ParamsError::Unrouted`] for mistakes
    /// in the code.
    fn params<T: DeserializeOwned>(&self) -> Result<T, ParamsError>;

    /// Returns whether the request was routed to `controller`, as in
    /// `request.route_is(posts::show)`.
    fn route_is<C: Controller>(&self, controller: C) -> bool;

    /// Returns the record the route's [`RouteModel::PARAMETER`] names, found
    /// once per request, as the [`crate::routing::Bound`] extractor does.
    ///
    /// # Errors
    /// Returns a `404` when the key doesn't parse or names no record, the
    /// error from [`RouteModel::find`], or an error when the request has no
    /// route or the route has no parameter for `T`.
    async fn model<T: RouteModel>(&self) -> Result<Rc<T>, Error>;

    /// Deserializes the query string into a typed value.
    ///
    /// # Errors
    /// Returns [`QueryError`] when deserialization fails.
    fn query<T: DeserializeOwned>(&self) -> Result<T, QueryError>;

    /// Returns a cookie jar for this request.
    ///
    /// Pass the application's [`Processor`], injected as `&Processor`. The jar
    /// copies the `Cookie` header, parses incoming cookies when read, and
    /// queues response cookies for [`cookies`](crate::http::middleware::cookies)
    /// to emit. [`Self::extract_head_with`] supplies the same jar when given the
    /// processor as its options. Body extraction can run while the jar is open.
    /// Available with the `cookies` feature.
    ///
    /// # Errors
    /// Returns [`CookieError::Disabled`] when cookie middleware did not mark
    /// this request. Header and parse failures are returned by the jar's reads.
    #[cfg(feature = "cookies")]
    fn cookies<'processor>(&self, processor: &'processor Processor) -> Result<CookieJar<'processor>, CookieError>;

    /// Runs an asynchronous metadata extractor.
    ///
    /// The request is borrowed immutably. Its head, extensions, and body remain
    /// in place through success, error, unwinding, and cancellation.
    /// Outputs may borrow request metadata. The options are a static unit value.
    /// Built-in buffered extractors use a 2 MiB collection budget; Multipart uses
    /// its default field limits. Use [`Self::extract_body_with`] for application
    /// settings. Body-limit middleware enforces payload bytes independently.
    ///
    /// # Errors
    /// Returns the error produced by the extractor.
    async fn extract_head<'r, E>(&'r self) -> Result<E, E::Error>
    where
        E: FromRequestHead<'r, 'static>;

    /// Runs an asynchronous metadata extractor with explicit options.
    ///
    /// Options carry limits or configuration and stay outside the request.
    /// Outputs may borrow request metadata, the options, or both. Independent
    /// lifetimes let options-only outputs avoid prolonging the request borrow;
    /// Rust enforces any relationships imposed by the extractor. The head,
    /// extensions, and body remain in place on success, error, unwinding, and
    /// cancellation. Neither the options nor the future requires `Clone`,
    /// `Send`, `Sync`, or `'static`.
    ///
    /// # Errors
    /// Returns the error produced by the extractor.
    async fn extract_head_with<'r, 'o, E, O>(&'r self, options: &'o O) -> Result<E, E::Error>
    where
        E: FromRequestHead<'r, 'o, O>,
        O: ?Sized;

    /// Runs a body extractor with its default configuration.
    ///
    /// When first polled, this replaces the body with an empty body and transfers
    /// the remaining body to the extractor. The head and extensions stay in place
    /// on success, error, unwinding, and cancellation. The consumed body is never
    /// replayed. Dropping the future before polling leaves the request intact.
    /// Outputs may borrow request metadata. The options are a static unit value.
    /// Built-in buffered extractors use a 2 MiB collection budget; Multipart uses
    /// its default field limits. Use [`Self::extract_body_with`] for application
    /// settings. Body-limit middleware enforces payload bytes independently.
    ///
    /// # Errors
    /// Returns the error produced by the extractor.
    async fn extract_body<'r, E>(&'r mut self) -> Result<E, E::Error>
    where
        E: FromRequestBody<'r, 'static>;

    /// Runs a body extractor with explicit options.
    ///
    /// Body ownership and cancellation follow [`Self::extract_body`]. The
    /// options stay outside the request and are borrowed independently of its
    /// metadata. For built-in buffered extractors pass
    /// [`super::body::BufferedBodyLimit`]; for Multipart pass
    /// [`super::multipart::MultipartLimits`]. Custom extractors choose their own
    /// options type. Outputs may borrow metadata or options and must own their
    /// body-derived data. Neither the options nor the future requires `Clone`,
    /// `Send`, `Sync`, or `'static`.
    ///
    /// # Errors
    /// Returns the error produced by the extractor.
    async fn extract_body_with<'r, 'o, E, O>(&'r mut self, options: &'o O) -> Result<E, E::Error>
    where
        E: FromRequestBody<'r, 'o, O>,
        O: ?Sized;
}

impl RequestExt for Request {
    #[inline]
    fn remote_addr(&self) -> Option<&SocketAddr> {
        self.extensions().get::<ConnectionInfo>()?.remote.socket_addr()
    }

    #[inline]
    fn local_addr(&self) -> Option<&SocketAddr> {
        self.extensions().get::<ConnectionInfo>()?.local.socket_addr()
    }

    #[inline]
    fn scheme(&self) -> Option<&Scheme> {
        match self.extensions().get::<RequestMetadata>() {
            Some(metadata) => metadata.scheme(),
            None => self.uri().scheme().or_else(|| self.transport_scheme()),
        }
    }

    #[inline]
    fn transport_scheme(&self) -> Option<&Scheme> {
        self.extensions().get::<ConnectionInfo>().map(|info| &info.scheme)
    }

    #[inline]
    fn authority(&self) -> Option<&http::uri::Authority> {
        match self.extensions().get::<RequestMetadata>() {
            Some(metadata) => metadata.authority(),
            None => self.uri().authority(),
        }
    }

    #[inline]
    fn original_uri(&self) -> &Uri {
        self.extensions()
            .get::<RequestMetadata>()
            .map_or_else(|| self.uri(), RequestMetadata::original_uri)
    }

    #[inline]
    fn client_ip(&self) -> Option<IpAddr> {
        match self.extensions().get::<RequestMetadata>() {
            Some(metadata) => metadata.client_ip(),
            None => self.remote_addr().map(SocketAddr::ip),
        }
    }

    #[inline]
    fn origin(&self) -> Option<Uri> {
        self.extensions().get::<RequestMetadata>()?.origin()
    }

    fn param<T: DeserializeOwned>(&self, name: &str) -> Result<T, ParamError> {
        let context = context::installed().ok_or_else(|| ParamError::Missing { name: name.to_owned() })?;
        let route = context
            .route()
            .ok_or_else(|| ParamError::Missing { name: name.to_owned() })?;
        route.param(name)
    }

    fn params<T: DeserializeOwned>(&self) -> Result<T, ParamsError> {
        let context = context::installed().ok_or(ParamsError::Unrouted)?;
        let route = context.route().ok_or(ParamsError::Unrouted)?;
        route.params_as()
    }

    #[inline]
    async fn model<T: RouteModel>(&self) -> Result<Rc<T>, Error> {
        crate::routing::binding::find::<T>().await
    }

    #[inline]
    fn route_is<C: Controller>(&self, controller: C) -> bool {
        context::installed()
            .as_deref()
            .and_then(context::Context::route)
            .is_some_and(|route| route.is(controller))
    }

    #[inline]
    fn query<T: DeserializeOwned>(&self) -> Result<T, QueryError> {
        serde_qs::from_str(self.uri().query().unwrap_or("")).map_err(QueryError::from)
    }

    #[cfg(feature = "cookies")]
    #[inline]
    fn cookies<'processor>(&self, processor: &'processor Processor) -> Result<CookieJar<'processor>, CookieError> {
        CookieJar::open(self, processor)
    }

    #[inline]
    async fn extract_head<'r, E>(&'r self) -> Result<E, E::Error>
    where
        E: FromRequestHead<'r, 'static>,
    {
        self.extract_head_with::<E, _>(&()).await
    }

    #[inline]
    async fn extract_head_with<'r, 'o, E, O>(&'r self, options: &'o O) -> Result<E, E::Error>
    where
        E: FromRequestHead<'r, 'o, O>,
        O: ?Sized,
    {
        E::from_head(self, options).await
    }

    #[inline]
    async fn extract_body<'r, E>(&'r mut self) -> Result<E, E::Error>
    where
        E: FromRequestBody<'r, 'static>,
    {
        self.extract_body_with::<E, _>(&()).await
    }

    #[inline]
    async fn extract_body_with<'r, 'o, E, O>(&'r mut self, options: &'o O) -> Result<E, E::Error>
    where
        E: FromRequestBody<'r, 'o, O>,
        O: ?Sized,
    {
        let body = std::mem::take(self.body_mut());
        E::from_body(self, body, options).await
    }
}
