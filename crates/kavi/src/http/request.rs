use http::uri::Scheme;
use serde::de::DeserializeOwned;
use std::net::{IpAddr, SocketAddr};

use std::rc::Rc;

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};

use crate::{
    Error, context,
    dispatch::Controller,
    routing::{RouteFile, RouteModel},
};

use super::{
    Request, Uri, accept,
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

    /// Returns the client's IP address.
    ///
    /// Behind a trusted proxy it is the address the proxy reports; otherwise
    /// it is the socket peer's. An IPv4 address stays IPv4 even when a
    /// dual-stack listener sees it as `::ffff:203.0.113.5`. Unix-socket and
    /// in-memory connections have no IP address.
    fn ip(&self) -> Option<IpAddr>;

    /// Returns the captured HTTP(S) origin, if scheme and authority are both known.
    fn origin(&self) -> Option<Uri>;

    /// Returns the host the client asked for, without its port, such as
    /// `example.com`, honoring trusted proxies.
    fn host(&self) -> Option<&str>;

    /// Returns whether the request was made over HTTPS, honoring trusted proxies.
    fn is_secure(&self) -> bool;

    /// Returns the path the client requested, such as `/users/1`.
    ///
    /// Like every URL helper here, it describes the original request, before
    /// any rewrite; [`http::Request::uri`] is the effective, possibly
    /// rewritten, target.
    fn path(&self) -> &str;

    /// Returns the URL without its query string, such as
    /// `https://example.com/users`, when the origin is known.
    fn url(&self) -> Option<Uri>;

    /// Returns the URL with its query string, such as
    /// `https://example.com/users?page=2`, when the origin is known.
    fn full_url(&self) -> Option<Uri>;

    /// Returns the full URL with parameters added, replacing parameters of
    /// the same names, for links that change part of the current page's query:
    /// `request.full_url_with_query([("sort", "name")])?`.
    ///
    /// The parameters may be a map, a struct, or a list of key-value pairs.
    /// Replacing a list parameter such as `tags` also removes `tags[]` and
    /// `tags[0]`. Returns `None` when the origin is unknown.
    ///
    /// # Errors
    /// Returns an error when the parameters don't serialize to a map or pairs.
    fn full_url_with_query(&self, query: impl serde::Serialize) -> Result<Option<Uri>, Error>;

    /// Returns the full URL without the named parameters, such as the page
    /// number when a filter changes. Returns `None` when the origin is unknown.
    fn full_url_without_query<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Option<Uri>;

    /// Returns whether the path matches a pattern where `*` matches anything,
    /// as in `request.resembles("admin/*")`.
    ///
    /// Leading and trailing slashes don't matter. Write the pattern as
    /// readable text: it is percent-encoded as browsers encode a path, so
    /// `café/*` matches `/caf%C3%A9/menu`.
    fn resembles(&self, pattern: &str) -> bool;

    /// Returns the first value of a header as text, or `None` when it is
    /// missing or isn't visible ASCII.
    fn header(&self, name: impl http::header::AsHeaderName) -> Option<&str>;

    /// Returns the token of an `Authorization: Bearer` header, matching the
    /// scheme in any letter case. An empty token is `None`.
    fn bearer_token(&self) -> Option<&str>;

    /// Returns the ID that [`request_id`](crate::http::middleware::request_id)
    /// assigned, or `None` when the request didn't pass through it. An
    /// incoming `X-Request-Id` header alone is never trusted.
    fn id(&self) -> Option<&str>;

    /// Returns the media ranges of the `Accept` header, the most preferred
    /// first.
    ///
    /// Ranges are ordered by quality value, then by specificity
    /// (`text/html` before `text/*` before `*/*`), then by their order in the
    /// header. Ranges with `q=0` are left out.
    fn acceptable_types(&self) -> Vec<&str>;

    /// Returns whether the client accepts any of the given types.
    ///
    /// A type may be a full type, such as `"text/csv"`, or a short name, such
    /// as `"csv"`. A request without an `Accept` header accepts anything.
    fn accepts(&self, types: &[&str]) -> bool;

    /// Returns the type the client prefers among the given types.
    ///
    /// A type may be a short name, such as `"json"`. A client asking for a
    /// more specific version of a type, such as `application/vnd.api+json`
    /// for `"json"`, prefers that type, and a client whose most preferred
    /// range is `*/*` prefers the first type listed. Returns `None` when the
    /// client accepts none of them or sent no `Accept` header.
    fn prefers<'t>(&self, types: &[&'t str]) -> Option<&'t str>;

    /// Returns whether the client's most preferred type is JSON, such as
    /// `application/json` or `application/vnd.api+json`.
    fn wants_json(&self) -> bool;

    /// Returns whether the client expects a JSON response: the route is in the
    /// `api` route file, the client prefers JSON, or it made an
    /// `XMLHttpRequest`, other than an Inertia visit, that prefers no type.
    fn expects_json(&self) -> bool;

    /// Returns whether `X-Requested-With` marks the request as an `XMLHttpRequest`.
    fn ajax(&self) -> bool;

    /// Returns whether the browser is prefetching the page, from a
    /// `Purpose`, `Sec-Purpose`, or `X-Moz` header of `prefetch`.
    fn prefetch(&self) -> bool;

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

    /// Returns the value of a request cookie as the browser sent it, decoded,
    /// verified, or decrypted by the application's cookie [`Processor`].
    ///
    /// The processor is resolved from the application's services; without
    /// one, the default configuration decodes the value. A cookie that fails
    /// to decode, verify, or decrypt is `None`, as is a malformed `Cookie`
    /// header. Use [`Self::cookies`] for the whole jar and its errors.
    /// Available with the `cookies` feature.
    #[cfg(feature = "cookies")]
    async fn cookie(&self, name: &str) -> Option<String>;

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
    fn ip(&self) -> Option<IpAddr> {
        let ip = match self.extensions().get::<RequestMetadata>() {
            Some(metadata) => metadata.client_ip(),
            None => self.remote_addr().map(SocketAddr::ip),
        };
        ip.map(|ip| ip.to_canonical())
    }

    #[inline]
    fn origin(&self) -> Option<Uri> {
        self.extensions().get::<RequestMetadata>()?.origin()
    }

    #[inline]
    fn host(&self) -> Option<&str> {
        self.authority().map(http::uri::Authority::host)
    }

    #[inline]
    fn is_secure(&self) -> bool {
        self.scheme() == Some(&Scheme::HTTPS)
    }

    #[inline]
    fn path(&self) -> &str {
        self.original_uri().path()
    }

    fn url(&self) -> Option<Uri> {
        absolute(self, None)
    }

    fn full_url(&self) -> Option<Uri> {
        absolute(self, self.original_uri().query())
    }

    fn full_url_with_query(&self, query: impl serde::Serialize) -> Result<Option<Uri>, Error> {
        let query = super::query::Addition::new(query)?.apply(self.original_uri().query());
        Ok(absolute(self, Some(&query)))
    }

    fn full_url_without_query<'a>(&self, names: impl IntoIterator<Item = &'a str>) -> Option<Uri> {
        let names: Vec<&str> = names.into_iter().collect();
        let query = super::query::without(self.original_uri().query(), &names);
        absolute(self, Some(&query))
    }

    fn resembles(&self, pattern: &str) -> bool {
        let path = self.path().trim_matches('/');
        let pattern = pattern.trim_matches('/');
        let pattern = utf8_percent_encode(pattern, PATH_TEXT).to_string();
        glob(pattern.as_bytes(), path.as_bytes())
    }

    #[inline]
    fn header(&self, name: impl http::header::AsHeaderName) -> Option<&str> {
        self.headers().get(name).and_then(|value| value.to_str().ok())
    }

    fn bearer_token(&self) -> Option<&str> {
        let (scheme, token) = self.header(http::header::AUTHORIZATION)?.split_once(' ')?;
        let token = token.trim_start();
        (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
    }

    #[inline]
    fn id(&self) -> Option<&str> {
        self.extensions().get::<RequestId>().and_then(|id| id.0.to_str().ok())
    }

    #[inline]
    fn acceptable_types(&self) -> Vec<&str> {
        accept::acceptable_types(self.headers())
    }

    fn accepts(&self, types: &[&str]) -> bool {
        if !self.headers().contains_key(http::header::ACCEPT) {
            return true;
        }
        self.acceptable_types().into_iter().any(|range| {
            accept::is_wildcard(range)
                || types
                    .iter()
                    .any(|kind| accept::matches(range, &accept::full_type(kind)))
        })
    }

    fn prefers<'t>(&self, types: &[&'t str]) -> Option<&'t str> {
        self.acceptable_types().into_iter().find_map(|range| {
            if accept::is_wildcard(range) {
                return types.first().copied();
            }
            types.iter().copied().find(|kind| {
                let kind = accept::full_type(kind);
                accept::matches(range, &kind) || accept::matches(&kind, range)
            })
        })
    }

    #[inline]
    fn wants_json(&self) -> bool {
        self.acceptable_types()
            .first()
            .is_some_and(|range| accept::is_json(range))
    }

    fn expects_json(&self) -> bool {
        let api = context::installed()
            .as_deref()
            .and_then(context::Context::route)
            .is_some_and(|route| route.file() == Some(RouteFile::Api));
        if api || self.wants_json() {
            return true;
        }
        let accepts_anything = self
            .acceptable_types()
            .first()
            .is_none_or(|range| accept::is_wildcard(range));
        self.ajax() && self.header("x-inertia").is_none() && accepts_anything
    }

    #[inline]
    fn ajax(&self) -> bool {
        self.header("x-requested-with") == Some("XMLHttpRequest")
    }

    fn prefetch(&self) -> bool {
        let sec_purpose = self.header("sec-purpose").and_then(|value| value.split(';').next());
        [sec_purpose, self.header("purpose"), self.header("x-moz")]
            .into_iter()
            .flatten()
            .any(|value| value.trim().eq_ignore_ascii_case("prefetch"))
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

    #[cfg(feature = "cookies")]
    async fn cookie(&self, name: &str) -> Option<String> {
        match crate::service::<Processor>().await {
            Ok(processor) => super::cookies::read(self, &processor, name),
            Err(_) => super::cookies::read(self, &Processor::from(super::cookies::ProcessorConfig::default()), name),
        }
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

/// The request ID that [`request_id`](crate::http::middleware::request_id) assigned.
#[derive(Clone, Debug)]
pub(crate) struct RequestId(pub(crate) http::HeaderValue);

/// Characters a browser percent-encodes in a path, besides non-ASCII ones.
const PATH_TEXT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// Builds an absolute URL on the request's origin from its original path.
fn absolute(request: &Request, query: Option<&str>) -> Option<Uri> {
    let origin = request.origin()?;
    let path = request.path();
    let path_and_query = match query {
        Some(query) if !query.is_empty() => format!("{path}?{query}"),
        _ => path.to_owned(),
    };
    Uri::builder()
        .scheme(origin.scheme()?.clone())
        .authority(origin.authority()?.clone())
        .path_and_query(path_and_query)
        .build()
        .ok()
}

/// Matches `text` against a pattern in which `*` matches any run of bytes.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && pattern[p] == b'*' {
            backtrack = Some((p, t));
            p += 1;
        } else if p < pattern.len() && pattern[p] == text[t] {
            p += 1;
            t += 1;
        } else if let Some((star, matched)) = backtrack {
            p = star + 1;
            t = matched + 1;
            backtrack = Some((star, matched + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&byte| byte == b'*')
}
