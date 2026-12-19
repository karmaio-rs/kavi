use bytes::Bytes;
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
    Body, Request, Uri, accept,
    extract::{FromRequestBody, FromRequestHead, ParamError, ParamsError},
    input::{self, Input, JsonInput},
    metadata::RequestMetadata,
};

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
/// Import this trait alongside [`Request`] to access connection and routing
/// metadata, read typed input from the query string and the body, and run
/// extractors.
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
    /// [`crate::context::Context::route`] for the route's other details. A
    /// fallback's parameters are the captures of its group's domain and
    /// prefix. Values remain those recognized from the original URI, even
    /// after URI changes.
    ///
    /// # Errors
    /// Returns [`ParamError::Missing`] for an absent parameter or an unrouted
    /// request, [`ParamError::Invalid`], a `404`, when the value doesn't parse,
    /// or [`ParamError::Mismatch`] when `T` can't hold one value.
    fn param<T: DeserializeOwned>(&self, name: &str) -> Result<T, ParamError>;

    /// Deserializes all of the route's parameters into `T`.
    ///
    /// `T` may be one value, a tuple in parameter order, or a struct whose
    /// fields name the parameters. Domain parameters come before path
    /// parameters. A trailing optional parameter the request left out is
    /// absent, so deserialize it into an `Option`. Values are decoded by the
    /// router and are never interpreted as query-string syntax.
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

    /// Reads the query string into an [`Input`] struct.
    ///
    /// Fields are parsed from text and nest by their bracketed names, as in a
    /// form: `?page=2&filter[status]=open`. Registered input transforms, such
    /// as [`trim_strings`](super::middleware::trim_strings), apply. The
    /// struct's rules and `check` hook run as for [`Self::parse`], which makes
    /// reading async.
    ///
    /// A struct marked `#[input(lenient)]` never fails on a field: a field
    /// that doesn't fit or fails a rule falls back to its default, or to
    /// `None`. Use it for filters and sorting, where a stale link should still
    /// show the page.
    ///
    /// # Errors
    /// Returns [`InvalidInput`](input::InvalidInput) as a `400` when the query
    /// string doesn't fit `T`: a bad query string is a bad link, with no form
    /// to send back. A malformed field name, such as `a[b`, or more fields
    /// than the `input` section allows, also fails.
    async fn query<T: Input>(&self) -> Result<T, Error>;

    /// Reads a form or a JSON object from the body into an [`Input`] struct.
    ///
    /// A URL-encoded or multipart form and a JSON object all fill the same
    /// struct, so one handler serves a browser form and a JSON client. Form
    /// fields are parsed from text, and uploads fill [`UploadedFile`](input::UploadedFile)
    /// fields. An empty body without a content type reads as an empty form.
    ///
    /// The first body read loads the whole body under its ceiling, set by
    /// [`body_limit`](super::middleware::body_limit) and 2 MiB without it, and
    /// later reads share it, so middleware and the controller may both read it.
    /// Registered input transforms apply to text as it's read. The struct's
    /// `#[validate(..)]` rules run, then its `check` hook once every field is
    /// valid.
    ///
    /// # Errors
    /// Returns [`InvalidInput`](input::InvalidInput), a `422`, listing every
    /// field that doesn't fit `T` or fails a rule, or the errors its `check`
    /// hook returned. A browser with a session is redirected back to the form
    /// instead, by the error handler; see [`crate::validation::respond`]. A
    /// body that is neither a form nor JSON is a
    /// `415`, malformed JSON or field names a `400`, a body or form over its
    /// limits a `413`, and a body already taken with [`Self::take_body`] a `500`.
    async fn parse<T: Input>(&mut self) -> Result<T, Error>;

    /// Reads a JSON body of any shape `T` accepts: an [`Input`] struct, or a list of them.
    ///
    /// The body loads and is shared as for [`Self::parse`], and the rules and
    /// `check` hooks of the structs it holds run as they do there.
    ///
    /// # Errors
    /// Returns [`InvalidInput`](input::InvalidInput), a `422`, listing every
    /// problem in the JSON, a `415` when the body isn't JSON, and a `400` when it
    /// doesn't parse. Loading fails as for [`Self::parse`].
    async fn json<T: JsonInput>(&mut self) -> Result<T, Error>;

    /// Returns the body's exact bytes, such as for checking a webhook's signature.
    ///
    /// The body loads and is shared as for [`Self::parse`], so the same body
    /// can be parsed afterward. Input transforms never apply. A multipart
    /// body's bytes aren't kept, so it returns `None`.
    ///
    /// # Errors
    /// Returns the error that stopped the body from loading, as for [`Self::parse`].
    async fn content(&mut self) -> Result<Option<Bytes>, Error>;

    /// Takes the body's stream, for reading it as it arrives instead of loading it.
    ///
    /// Use it to stream a large upload straight to other storage, as
    /// [`Multipart`](super::multipart::Multipart) does. The body can be taken
    /// only once, and not after it was loaded.
    ///
    /// # Errors
    /// Returns a `500` when the body was already loaded or taken.
    fn take_body(&mut self) -> Result<Body, Error>;

    /// Registers a transform that every later input read applies to text values.
    ///
    /// The transform receives each text value with its field's dotted path,
    /// such as `items.0.name`, and returns the new text, or `None` to make the
    /// value null, which counts as missing unless the field is an `Option`.
    /// Transforms run in the order they were registered, for the rest of the
    /// request, on the query string and the body, including a body that
    /// already loaded. [`content`](Self::content) is never transformed.
    ///
    /// ```rust
    /// use kavi::{dispatch::{Next, middleware}, http::{Request, RequestExt, Response}};
    ///
    /// #[middleware]
    /// async fn lowercase_emails(request: &mut Request, next: Next<'_>) -> Response {
    ///     request.transform_input(|field, value| {
    ///         Some(if field == "email" { value.to_lowercase() } else { value })
    ///     });
    ///     next.run(request).await
    /// }
    /// ```
    fn transform_input(&mut self, transform: impl Fn(&str, String) -> Option<String> + 'static);

    /// Returns a typed request cookie, or `None` when the browser didn't send
    /// it or its value doesn't fit the type.
    ///
    /// An encrypted cookie is decrypted, on any route, and a value that fails
    /// to decrypt, such as one a visitor changed, is `None`. Cookies the
    /// response sends aren't visible here. When the browser sends the name
    /// more than once, the first value that decrypts and fits counts.
    /// Available with the `cookies` feature.
    ///
    /// ```rust
    /// use kavi::http::{Request, RequestExt, cookie::Cookie};
    /// use serde::{Deserialize, Serialize};
    ///
    /// #[derive(Cookie, Serialize, Deserialize)]
    /// #[cookie(name = "theme", forever, plain, http_only = false)]
    /// #[serde(rename_all = "lowercase")]
    /// enum Theme {
    ///     Light,
    ///     Dark,
    /// }
    ///
    /// fn theme(request: &Request) -> Theme {
    ///     request.cookie::<Theme>().unwrap_or(Theme::Light)
    /// }
    /// ```
    #[cfg(feature = "cookies")]
    fn cookie<T: crate::http::cookie::TypedCookie>(&self) -> Option<T>;

    /// Returns the value of a request cookie by name, or `None` when the
    /// browser didn't send it.
    ///
    /// Use it for cookies that aren't declared as types: ones scripts or
    /// other services set, and names known only at run time. Behind
    /// [`encrypt_cookies`](crate::http::cookie::encrypt_cookies), the value is
    /// decrypted unless its name is excepted, and a value that fails to
    /// decrypt is `None`; a `plain` typed cookie read by name there needs its
    /// name excepted. Cookies the response sends aren't visible here. When the
    /// browser sends a name more than once, the first value that decrypts
    /// counts. Available with the `cookies` feature.
    #[cfg(feature = "cookies")]
    fn cookie_named(&self, name: &str) -> Option<String>;

    /// Returns the request's session.
    ///
    /// `start_session` reads the session before the controller runs and saves
    /// it once the response is ready. Available with the `session` feature.
    ///
    /// # Errors
    /// Returns a `500` with a [`NoSession`](crate::http::session::NoSession) source
    /// when `start_session` didn't run for this request, or already saved its
    /// session, as for middleware registered outside `start_session`.
    #[cfg(feature = "session")]
    fn session(&self) -> Result<crate::http::session::Session, Error>;

    /// Returns the input a previous form submission flashed to the session,
    /// at a dot-notation path such as `email` or `address.city`, as
    /// [`Session::old`](crate::http::session::Session::old) does.
    ///
    /// Returns `None` without a session, when the field wasn't flashed, or
    /// when its value isn't a `T`. Available with the `session` feature.
    #[cfg(feature = "session")]
    fn old<T: DeserializeOwned>(&self, path: &str) -> Option<T>;

    /// Runs an asynchronous metadata extractor.
    ///
    /// The request is borrowed immutably. Its head, extensions, and body remain
    /// in place through success, error, unwinding, and cancellation.
    /// Outputs may borrow request metadata. The options are a static unit value.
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

    /// Runs a reader of the loaded body, such as [`super::extract::Json`].
    ///
    /// The body loads and is shared as for [`Self::parse`], so any number of
    /// readers may run. Outputs may borrow request metadata.
    ///
    /// # Errors
    /// Returns the error that stopped the body from loading, or the reader's error.
    async fn extract_body<'r, E>(&'r mut self) -> Result<E, Error>
    where
        E: FromRequestBody<'r>;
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
        let captured = context
            .captured()
            .ok_or_else(|| ParamError::Missing { name: name.to_owned() })?;
        captured.param(name)
    }

    fn params<T: DeserializeOwned>(&self) -> Result<T, ParamsError> {
        let context = context::installed().ok_or(ParamsError::Unrouted)?;
        let captured = context.captured().ok_or(ParamsError::Unrouted)?;
        captured.params_as()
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

    async fn query<T: Input>(&self) -> Result<T, Error> {
        let value = input::decode_query(self.uri().query().unwrap_or_default())?;
        input::checked(value, self, http::StatusCode::BAD_REQUEST).await
    }

    async fn parse<T: Input>(&mut self) -> Result<T, Error> {
        crate::validation::record_form(T::FORM);
        input::load(self).await?.parse(self).await
    }

    async fn json<T: JsonInput>(&mut self) -> Result<T, Error> {
        // JSON isn't a form, so its errors are flashed under no form name.
        crate::validation::record_form(None);
        input::load(self).await?.json(self).await
    }

    async fn content(&mut self) -> Result<Option<Bytes>, Error> {
        Ok(input::load(self).await?.bytes().cloned())
    }

    #[inline]
    fn take_body(&mut self) -> Result<Body, Error> {
        input::take(self)
    }

    #[inline]
    fn transform_input(&mut self, transform: impl Fn(&str, String) -> Option<String> + 'static) {
        input::register_transform(Rc::new(transform));
    }

    #[cfg(feature = "cookies")]
    #[inline]
    fn cookie<T: crate::http::cookie::TypedCookie>(&self) -> Option<T> {
        super::cookie::read_typed(self)
    }

    #[cfg(feature = "cookies")]
    #[inline]
    fn cookie_named(&self, name: &str) -> Option<String> {
        super::cookie::read(self, name)
    }

    #[cfg(feature = "session")]
    #[inline]
    fn session(&self) -> Result<crate::http::session::Session, Error> {
        crate::http::session::of_request()
    }

    #[cfg(feature = "session")]
    fn old<T: DeserializeOwned>(&self, path: &str) -> Option<T> {
        crate::http::session::Session::current()?.old(path)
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

    async fn extract_body<'r, E>(&'r mut self) -> Result<E, Error>
    where
        E: FromRequestBody<'r>,
    {
        let body = input::load(self).await?;
        E::from_body(self, &body).await.map_err(Into::into)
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
