use std::fmt::Write as _;

use jiff::SignedDuration;

use crate::{
    dispatch::Next,
    http::{
        HeaderValue, Method, Request, Response, StatusCode,
        conditional::Conditions,
        header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, ETAG, LAST_MODIFIED, SET_COOKIE, TRANSFER_ENCODING},
    },
};

/// The largest in-memory body [`cache_headers`] hashes for an `ETag`.
const ETAG_LIMIT: usize = 1024 * 1024;

/// The `Cache-Control` policy and validators [`cache_headers`] applies.
///
/// ```rust
/// use jiff::SignedDuration;
/// use kavi::http::middleware::CacheOptions;
///
/// let options = CacheOptions::new().public().max_age(SignedDuration::from_secs(300)).etag();
/// ```
#[derive(Clone, Copy, Debug, Default)]
#[must_use = "cache options do nothing unless they're passed to `cache_headers`"]
pub struct CacheOptions {
    visibility: Option<Visibility>,
    no_cache: bool,
    no_store: bool,
    must_revalidate: bool,
    immutable: bool,
    max_age: Option<SignedDuration>,
    s_maxage: Option<SignedDuration>,
    etag: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    Public,
    Private,
}

impl CacheOptions {
    /// Starts an empty policy that adds no directives.
    pub const fn new() -> Self {
        Self {
            visibility: None,
            no_cache: false,
            no_store: false,
            must_revalidate: false,
            immutable: false,
            max_age: None,
            s_maxage: None,
            etag: false,
        }
    }

    /// Adds `public`, so shared caches such as CDNs may store the response.
    ///
    /// A response that sets cookies is marked `private` instead.
    pub const fn public(mut self) -> Self {
        self.visibility = Some(Visibility::Public);
        self
    }

    /// Adds `private`, so only the client's own cache may store the response.
    pub const fn private(mut self) -> Self {
        self.visibility = Some(Visibility::Private);
        self
    }

    /// Adds `no-cache`, so caches must revalidate before every reuse.
    pub const fn no_cache(mut self) -> Self {
        self.no_cache = true;
        self
    }

    /// Adds `no-store`, so no cache may store the response.
    pub const fn no_store(mut self) -> Self {
        self.no_store = true;
        self
    }

    /// Adds `must-revalidate`, so caches must revalidate once the response is stale.
    pub const fn must_revalidate(mut self) -> Self {
        self.must_revalidate = true;
        self
    }

    /// Adds `immutable`, so clients skip revalidation while the response is fresh.
    pub const fn immutable(mut self) -> Self {
        self.immutable = true;
        self
    }

    /// Adds `max-age`, in whole seconds. A negative age counts as zero.
    pub const fn max_age(mut self, age: SignedDuration) -> Self {
        self.max_age = Some(age);
        self
    }

    /// Adds `s-maxage`, the shared caches' lifetime, in whole seconds. A
    /// negative age counts as zero.
    pub const fn s_maxage(mut self, age: SignedDuration) -> Self {
        self.s_maxage = Some(age);
        self
    }

    /// Tags small in-memory responses with an `ETag` and answers matching
    /// conditional requests with `304 Not Modified`.
    pub const fn etag(mut self) -> Self {
        self.etag = true;
        self
    }

    fn cache_control(&self, sets_cookies: bool) -> Option<HeaderValue> {
        let mut value = String::new();
        let mut push = |directive: &str| {
            if !value.is_empty() {
                value.push_str(", ");
            }
            value.push_str(directive);
        };
        match self.visibility {
            Some(Visibility::Public) if sets_cookies => push("private"),
            Some(Visibility::Public) => push("public"),
            Some(Visibility::Private) => push("private"),
            None => {}
        }
        for (set, directive) in [
            (self.no_cache, "no-cache"),
            (self.no_store, "no-store"),
            (self.must_revalidate, "must-revalidate"),
        ] {
            if set {
                push(directive);
            }
        }
        if let Some(age) = self.max_age {
            push(&format!("max-age={}", age.as_secs().max(0)));
        }
        if let Some(age) = self.s_maxage {
            push(&format!("s-maxage={}", age.as_secs().max(0)));
        }
        if self.immutable {
            push("immutable");
        }
        (!value.is_empty()).then(|| HeaderValue::try_from(value).ok()).flatten()
    }
}

/// Sets `Cache-Control` on successful `GET` and `HEAD` responses, and
/// optionally tags them for revalidation.
///
/// ```rust
/// use jiff::SignedDuration;
/// use kavi::{dispatch::controller, http::{Request, middleware::{CacheOptions, cache_headers}}, routing::Router};
///
/// #[controller]
/// async fn pricing(_request: &mut Request) -> &'static str { "plans" }
///
/// fn routes(route: &mut Router) {
///     route
///         .get("/pricing", pricing)
///         .middleware(cache_headers(CacheOptions::new().public().max_age(SignedDuration::from_secs(300)).etag()));
/// }
/// ```
///
/// Only `2xx` responses to `GET` and `HEAD` change, so failures are never
/// cached. A `Cache-Control` the handler set itself wins. A shared cache must
/// never store someone's cookie, so `public` becomes `private` on a response
/// that already carries `Set-Cookie` or queued cookies when this middleware
/// sees it; cookies added by middleware further out aren't visible here.
///
/// With [`CacheOptions::etag`], a `200` response whose body is in memory and
/// at most 1 MiB, and that has no `ETag` yet, gets a strong tag hashed from
/// its bytes. Streams and files get no computed tag; files carry their own.
/// The request's `If-None-Match`, `If-Modified-Since`, `If-Match`, and
/// `If-Unmodified-Since` are then evaluated against the response's `ETag` and
/// `Last-Modified`, by the same rules as file responses: a current client copy
/// gets `304 Not Modified` without a body, and a failed precondition gets
/// `412 Precondition Failed`.
///
/// The middleware is exclusive: the setting closest to the route replaces
/// those further out.
#[crate::dispatch::middleware(exclusive, crate = "crate")]
pub async fn cache_headers(request: &mut Request, next: Next<'_>, options: &CacheOptions) -> Response {
    let cacheable = matches!(*request.method(), Method::GET | Method::HEAD);
    let conditions = (cacheable && options.etag).then(|| Conditions::from_request(request));
    let mut response = next.run(request).await;
    if !cacheable || !response.status().is_success() {
        return response;
    }

    if !response.headers().contains_key(CACHE_CONTROL)
        && let Some(value) = options.cache_control(sets_cookies(&response))
    {
        response.headers_mut().insert(CACHE_CONTROL, value);
    }

    let Some(conditions) = conditions else {
        return response;
    };
    if response.status() == StatusCode::OK
        && !response.headers().contains_key(ETAG)
        && let Some(etag) = response.body().buffered().and_then(content_etag)
    {
        response.headers_mut().insert(ETAG, etag);
    }
    let modified = response
        .headers()
        .get(LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok());
    match conditions.evaluate(response.headers().get(ETAG), modified) {
        Some(status) => not_modified(response, status),
        None => response,
    }
}

/// Reports whether the response sets cookies at this point in the chain.
fn sets_cookies(response: &Response) -> bool {
    #[cfg(feature = "cookies")]
    if crate::http::cookie::has_pending(response) {
        return true;
    }
    response.headers().contains_key(SET_COOKIE)
}

/// Hashes an in-memory body into a strong, quoted entity tag.
fn content_etag(bytes: &[u8]) -> Option<HeaderValue> {
    if bytes.len() > ETAG_LIMIT {
        return None;
    }
    let mut value = String::with_capacity(34);
    let _ = write!(value, "\"{:032x}\"", xxhash_rust::xxh3::xxh3_128(bytes));
    HeaderValue::try_from(value).ok()
}

/// Turns the response into a bodiless `304` or `412`, keeping its other headers.
fn not_modified(mut response: Response, status: StatusCode) -> Response {
    *response.status_mut() = status;
    response.body_mut().clear();
    let headers = response.headers_mut();
    headers.remove(CONTENT_TYPE);
    headers.remove(TRANSFER_ENCODING);
    if status == StatusCode::NOT_MODIFIED {
        headers.remove(CONTENT_LENGTH);
    } else {
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    response
}
