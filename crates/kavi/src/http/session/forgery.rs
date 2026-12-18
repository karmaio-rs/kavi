//! Cross-site request forgery (CSRF) protection.

use http::{HeaderValue, Method, StatusCode, header::SET_COOKIE};
use subtle::ConstantTimeEq;

use super::{NoSession, Session, SessionConfig, middleware::session_cookie};
use crate::{
    Error,
    config::AppConfig,
    dispatch::Next,
    http::{Request, RequestExt, Response, input::BodyFormat},
};

/// The cookie that holds the CSRF token for JavaScript clients.
const XSRF_COOKIE: &str = "XSRF-TOKEN";

/// The `403` failure [`prevent_request_forgery`] returns when a request's
/// CSRF token is missing or doesn't match the session's.
///
/// Its response carries an `X-CSRF-Error: token-mismatch` header, so clients
/// can tell an expired form from other `403` responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("CSRF token mismatch.")]
pub struct TokenMismatch;

impl TokenMismatch {
    fn into_error(self) -> Error {
        Error::with_message(StatusCode::FORBIDDEN, self.to_string(), self).with_header(
            http::HeaderName::from_static("x-csrf-error"),
            HeaderValue::from_static("token-mismatch"),
        )
    }
}

/// Which requests [`prevent_request_forgery`] checks, and how.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct RequestForgeryOptions {
    except: Vec<String>,
    origin_only: bool,
    allow_same_site: bool,
}

impl RequestForgeryOptions {
    /// Checks every path, with the CSRF token when the origin check doesn't pass.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Leaves these paths unchecked. A `*` matches anything, as in
    /// `webhooks/*`, and leading and trailing slashes don't matter.
    pub fn except<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.except.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Checks only `Sec-Fetch-Site`, with no CSRF token to fall back on, and
    /// stops setting the `XSRF-TOKEN` cookie.
    ///
    /// Browsers send `Sec-Fetch-Site` only over HTTPS, so with this setting
    /// every state-changing request over plain HTTP fails.
    pub fn origin_only(mut self) -> Self {
        self.origin_only = true;
        self
    }

    /// Also accepts `Sec-Fetch-Site: same-site`, for requests from other
    /// subdomains of the same site.
    pub fn allow_same_site(mut self) -> Self {
        self.allow_same_site = true;
        self
    }
}

/// Rejects cross-site requests that change state, with a `403`
/// [`TokenMismatch`].
///
/// `GET`, `HEAD`, and `OPTIONS` requests always pass, as do the paths the
/// options except. Another request passes when the browser says it comes from
/// the same origin, with `Sec-Fetch-Site: same-origin`. Otherwise it must
/// carry the session's CSRF token, in an `X-CSRF-TOKEN` header, an
/// `X-XSRF-TOKEN` header, or a top-level `_token` field of a form or JSON
/// body. Any one of them matching is enough. Headers are checked first, so a
/// request whose header carries the token never has its body loaded here.
/// Otherwise a form or JSON body is loaded whole, so a multipart upload
/// checked by its `_token` field can't be streamed afterward.
///
/// Every response sets the `XSRF-TOKEN` cookie, which JavaScript reads and
/// sends back in `X-XSRF-TOKEN`. It holds the session's token as it is,
/// because the token is meant to be read by the page and is checked against
/// the session.
///
/// It reads the session, so register it after
/// [`start_session`](super::start_session), as the [`web`](crate::http::middleware::web)
/// group does. Without a session it fails with a `500`.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn prevent_request_forgery(
    config: &SessionConfig,
    app: &AppConfig,
    request: &mut Request,
    next: Next<'_>,
    options: &RequestForgeryOptions,
) -> Result<Response, Error> {
    let session = request.session()?;
    let is_reading = matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let is_excepted = options.except.iter().any(|pattern| request.resembles(pattern));
    let allowed = is_reading
        || is_excepted
        || has_valid_origin(request, options)
        || (!options.origin_only && carries_token(request, &session.token()).await?);
    if !allowed {
        return Err(TokenMismatch.into_error());
    }

    let mut response = next.run(request).await;
    if !options.origin_only {
        let cookie = session_cookie(config, app, XSRF_COOKIE, &session.token(), false)?;
        response.headers_mut().append(SET_COOKIE, cookie);
    }
    Ok(response)
}

fn has_valid_origin(request: &Request, options: &RequestForgeryOptions) -> bool {
    match request.header("sec-fetch-site") {
        Some("same-origin") => true,
        Some("same-site") => options.allow_same_site,
        _ => false,
    }
}

/// Returns whether any token the request carries matches `expected`.
///
/// The headers are compared first. The body is loaded only when no header
/// matches, so a stale header can't hide a valid `_token` field.
async fn carries_token(request: &mut Request, expected: &str) -> Result<bool, Error> {
    let matches = |token: &str| !token.is_empty() && bool::from(token.as_bytes().ct_eq(expected.as_bytes()));
    if ["x-csrf-token", "x-xsrf-token"]
        .into_iter()
        .any(|name| request.header(name).is_some_and(matches))
    {
        return Ok(true);
    }
    if BodyFormat::of(request.headers()) == BodyFormat::Other {
        return Ok(false);
    }
    let body = crate::http::input::load(request).await?;
    Ok(body.token_field().is_some_and(|token| matches(&token)))
}

/// Returns the session's CSRF token, for a form's `_token` field or a
/// JavaScript client's `X-CSRF-TOKEN` header.
///
/// # Errors
/// Returns a `500` with a [`NoSession`] source when the current request has
/// no session, including outside every request.
pub fn csrf_token() -> Result<String, Error> {
    Session::current()
        .map(|session| session.token())
        .ok_or_else(|| Error::internal(NoSession))
}
