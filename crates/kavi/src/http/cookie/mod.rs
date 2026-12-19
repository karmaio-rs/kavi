//! Cookies, for small values the browser keeps between requests, such as a
//! theme or a dismissed banner.
//!
//! Declare a cookie as a type with [`#[derive(Cookie)]`](macro@Cookie), which
//! names it, sets its attributes, and encrypts it unless it's `plain`. Read it
//! with [`RequestExt::cookie`](super::RequestExt::cookie), send it with
//! [`ResponseExt::with_cookie`](super::ResponseExt::with_cookie), and remove
//! it with [`ResponseExt::without_cookie`](super::ResponseExt::without_cookie)
//! and its [`removal`](TypedCookie::removal):
//!
//! ```rust
//! use kavi::http::{Request, RequestExt, ResponseExt, Text, cookie::{Cookie, TypedCookie}};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Clone, Copy, Cookie, Serialize, Deserialize)]
//! #[cookie(name = "theme", forever, plain, http_only = false)]
//! #[serde(rename_all = "lowercase")]
//! enum Theme {
//!     Light,
//!     Dark,
//! }
//!
//! #[derive(Cookie, Serialize, Deserialize)]
//! #[cookie(name = "tour", max_age = "30d")]
//! struct Tour {
//!     step: u8,
//! }
//!
//! async fn toggle_theme(request: &mut Request) -> impl kavi::http::IntoResponse {
//!     let theme = match request.cookie::<Theme>() {
//!         Some(Theme::Dark) => Theme::Light,
//!         _ => Theme::Dark,
//!     };
//!     Text("Saved").with_cookie(theme).without_cookie(Tour::removal())
//! }
//! ```
//!
//! Cookies whose names aren't known until run time, or that scripts and other
//! services set, are read with
//! [`RequestExt::cookie_named`](super::RequestExt::cookie_named) and sent as
//! a `(name, value)` pair or a [`Cookie`](struct@Cookie) built with [`Cookie::new`]:
//!
//! ```rust
//! use jiff::ToSpan;
//! use kavi::http::{Request, RequestExt, ResponseExt, Text, cookie::Cookie};
//!
//! async fn track(request: &mut Request) -> impl kavi::http::IntoResponse {
//!     let campaign = request.cookie_named("campaign").unwrap_or_default();
//!     Text(campaign)
//!         .with_cookie(Cookie::new("campaign", "spring").max_age(30.days()))
//!         .without_cookie("referrer")
//! }
//! ```
//!
//! Cookies are sent when the application finishes the request, so they need
//! no middleware. The attributes a cookie doesn't set come from the session
//! config with the `session` feature: its path, domain, `Secure` setting, and
//! `SameSite`. Cookies are `HttpOnly` unless they say otherwise. Without the
//! `session` feature, the defaults are `Path=/`, `SameSite=Lax`, and `Secure`
//! when `APP_URL` uses `https`.
//!
//! Typed cookies are encrypted wherever they're sent, with the application's
//! `APP_KEY`. Cookies named with strings are encrypted on routes behind
//! [`encrypt_cookies`], which the [`web`](super::middleware::web) group
//! starts with, and sent and read as they are elsewhere.

mod encryption;
mod typed;
mod value;

pub use encryption::{CookieOptions, encrypt_cookies};
pub use kavi_macros::Cookie;
pub use typed::TypedCookie;
pub(crate) use typed::generated;
pub(crate) use typed::read as read_typed;

use std::time::{Duration, SystemTime};

use http::{
    HeaderMap, HeaderValue,
    header::{COOKIE, SET_COOKIE},
};
use jiff::{Timestamp, ZonedDateTimeArithmetic, tz::TimeZone};

use crate::http::{Request, Response};
use crate::{
    Error,
    config::AppConfig,
    context,
    crypt::{Encrypter, KeyError},
    service::ServiceRef,
};

/// The longest lifetime browsers keep a cookie for: 400 days.
const FOREVER: Duration = Duration::from_secs(400 * 24 * 60 * 60);

/// A cookie with attributes, sent with
/// [`ResponseExt::with_cookie`](super::ResponseExt::with_cookie).
///
/// ```rust
/// use jiff::ToSpan;
/// use kavi::http::{ResponseExt, Text, cookie::{Cookie, SameSite}};
///
/// let response = Text("Saved")
///     .with_cookie(Cookie::new("remember", "1").max_age(30.days()))
///     .with_cookie(Cookie::new("theme", "dark").forever().http_only(false))
///     .with_cookie(Cookie::new("embed", "1").same_site(SameSite::None).secure(true));
/// ```
///
/// A cookie without a lifetime lasts until the browser closes, and a
/// `(name, value)` pair converts to such a cookie. The path, domain, `Secure`,
/// and `SameSite` attributes it doesn't set come from the application's
/// defaults when it's sent, and it's `HttpOnly` unless it says otherwise.
#[derive(Clone, Debug)]
#[must_use = "a cookie does nothing unless it's attached to a response"]
pub struct Cookie {
    inner: cookie::Cookie<'static>,
    mode: Mode,
    /// Why a typed cookie's value couldn't be written, reported when it's sent.
    failure: Option<value::ValueError>,
}

/// Whether a queued cookie is encrypted when it's sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// A cookie named with a string: encrypted inside [`encrypt_cookies`]
    /// unless its name is excepted, and sent as it is elsewhere.
    Default,
    /// A typed cookie that's encrypted wherever it's sent.
    Encrypted,
    /// A typed `plain` cookie, never encrypted.
    Plain,
}

impl Cookie {
    /// Creates a cookie with a name and value, which lasts until the browser closes.
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            inner: cookie::Cookie::new(name.into(), value.into()),
            mode: Mode::Default,
            failure: None,
        }
    }

    /// Keeps the cookie for `lifetime`, such as `30.days()`, by setting its `Max-Age`.
    ///
    /// Accepts a jiff [`Span`](jiff::Span) or
    /// [`SignedDuration`](jiff::SignedDuration). Calendar units count from now
    /// in UTC. A negative lifetime expires the cookie at once.
    pub fn max_age(mut self, lifetime: impl Into<ZonedDateTimeArithmetic>) -> Self {
        let now = Timestamp::now().to_zoned_datetime(TimeZone::UTC);
        let lifetime = now.checked_add(lifetime).map_or(FOREVER, |until| {
            Duration::try_from(until.timestamp().duration_since(now.timestamp())).unwrap_or(Duration::ZERO)
        });
        self.inner.set_max_age(lifetime);
        self
    }

    /// Keeps the cookie until a time, such as a [`jiff::ZonedDateTime`] or
    /// [`Timestamp`], by setting its `Expires` attribute to the second.
    pub fn expires(mut self, at: impl Into<Timestamp>) -> Self {
        let at = at.into();
        let at = Duration::try_from(at.duration_since(Timestamp::UNIX_EPOCH))
            .map_or(SystemTime::UNIX_EPOCH, |since| SystemTime::UNIX_EPOCH + since);
        self.inner.set_expires(at);
        self
    }

    /// Keeps the cookie for 400 days, the longest that browsers allow, by setting its `Max-Age`.
    pub fn forever(mut self) -> Self {
        self.inner.set_max_age(FOREVER);
        self
    }

    /// Sends the cookie only with requests for `path` and the paths under it.
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.inner.set_path(path.into());
        self
    }

    /// Sends the cookie to `domain` and its subdomains.
    pub fn domain(mut self, domain: impl Into<String>) -> Self {
        self.inner.set_domain(domain.into());
        self
    }

    /// Sends the cookie only over HTTPS when `secure` is `true`, or over any
    /// connection when it's `false`.
    ///
    /// Without this call, the cookie follows the application's default.
    pub fn secure(mut self, secure: bool) -> Self {
        self.inner.set_secure(secure);
        self
    }

    /// Hides the cookie from JavaScript when `http_only` is `true`, or lets
    /// scripts read it when it's `false`. Cookies are `HttpOnly` by default.
    pub fn http_only(mut self, http_only: bool) -> Self {
        self.inner.set_http_only(http_only);
        self
    }

    /// Sets when the browser sends the cookie with requests from other sites.
    ///
    /// Without this call, the cookie follows the application's default.
    pub fn same_site(mut self, same_site: SameSite) -> Self {
        self.inner.set_same_site(cookie::SameSite::from(same_site));
        self
    }

    /// Returns the cookie's name.
    #[inline]
    pub fn name(&self) -> &str {
        self.inner.name()
    }

    /// Returns the cookie's value.
    #[inline]
    pub fn value(&self) -> &str {
        self.inner.value()
    }
}

impl<N: Into<String>, V: Into<String>> From<(N, V)> for Cookie {
    #[inline]
    fn from((name, value): (N, V)) -> Self {
        Self::new(name, value)
    }
}

/// The cookie that [`ResponseExt::without_cookie`](super::ResponseExt::without_cookie) removes.
///
/// A removal is a name, which uses the default path and domain, or a
/// [`Cookie`](struct@Cookie) with the path and domain it was set with. The browser deletes
/// its copy only when both match. A bare name doesn't convert to a [`Cookie`](struct@Cookie),
/// so it can't be sent by mistake:
///
/// ```compile_fail
/// use kavi::http::{ResponseExt, Text};
///
/// let response = Text("Saved").with_cookie("theme");
/// ```
#[derive(Clone, Debug)]
#[must_use = "a removal does nothing unless it's attached to a response"]
pub struct Removal(Cookie);

impl From<&str> for Removal {
    #[inline]
    fn from(name: &str) -> Self {
        Self::from(Cookie::new(name, ""))
    }
}

impl From<String> for Removal {
    #[inline]
    fn from(name: String) -> Self {
        Self::from(Cookie::new(name, ""))
    }
}

impl From<&String> for Removal {
    #[inline]
    fn from(name: &String) -> Self {
        Self::from(name.as_str())
    }
}

impl From<Cookie> for Removal {
    fn from(mut cookie: Cookie) -> Self {
        cookie.inner.make_removal();
        cookie.failure = None;
        Self(cookie)
    }
}

/// Converts the removal into the expired cookie that makes the browser delete its copy.
impl From<Removal> for Cookie {
    #[inline]
    fn from(removal: Removal) -> Self {
        removal.0
    }
}

/// The `SameSite` attribute of a cookie.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SameSite {
    /// The browser sends the cookie with top-level navigations from other sites.
    #[default]
    Lax,
    /// The browser sends the cookie only with requests from the same site.
    Strict,
    /// The browser sends the cookie with every request, including requests
    /// from other sites. Browsers reject a cookie with this value unless it's
    /// [`secure`](Cookie::secure).
    None,
}

impl From<SameSite> for cookie::SameSite {
    #[inline]
    fn from(same_site: SameSite) -> Self {
        match same_site {
            SameSite::Lax => Self::Lax,
            SameSite::Strict => Self::Strict,
            SameSite::None => Self::None,
        }
    }
}

/// The attributes a cookie gets when it doesn't set them itself.
pub(crate) struct Defaults {
    path: String,
    domain: Option<String>,
    secure: bool,
    same_site: SameSite,
}

impl Defaults {
    /// The defaults with no session config: `Path=/`, `SameSite=Lax`, and
    /// `Secure` when `APP_URL` uses `https`.
    pub(crate) fn from_app(app: Option<&AppConfig>) -> Self {
        Self {
            path: "/".to_owned(),
            domain: None,
            secure: app.is_some_and(|app| app.url.scheme_str() == Some("https")),
            same_site: SameSite::Lax,
        }
    }

    /// The defaults the session config sets.
    #[cfg(feature = "session")]
    pub(crate) fn from_session(session: &crate::http::session::SessionConfig, app: &AppConfig) -> Self {
        Self {
            path: session.path.clone(),
            domain: session.domain.clone(),
            secure: session.is_secure(app),
            same_site: session.same_site,
        }
    }

    /// The defaults of the current application.
    pub(crate) async fn current() -> Self {
        let app = crate::service::<AppConfig>().await.ok();
        #[cfg(feature = "session")]
        if let Some(app) = &app
            && let Ok(session) = crate::service::<crate::http::session::SessionConfig>().await
        {
            return Self::from_session(&session, app);
        }
        Self::from_app(app.as_deref())
    }

    /// Fills in the attributes the cookie leaves unset.
    fn apply(&self, cookie: &mut cookie::Cookie<'static>) {
        if cookie.path().is_none() {
            cookie.set_path(self.path.clone());
        }
        if cookie.domain().is_none()
            && let Some(domain) = &self.domain
        {
            cookie.set_domain(domain.clone());
        }
        if cookie.secure().is_none() {
            cookie.set_secure(self.secure);
        }
        if cookie.http_only().is_none() {
            cookie.set_http_only(true);
        }
        if cookie.same_site().is_none() {
            cookie.set_same_site(cookie::SameSite::from(self.same_site));
        }
    }

    /// Fills in the cookie's unset attributes and returns its `Set-Cookie` value.
    ///
    /// # Errors
    /// Returns a `500` with an [`InvalidCookie`] source when the cookie can't
    /// be sent as a header.
    #[cfg(feature = "session")]
    pub(crate) fn header(&self, cookie: Cookie) -> Result<HeaderValue, Error> {
        let mut cookie = cookie.inner;
        self.apply(&mut cookie);
        to_header(&cookie)
    }
}

/// A cookie that can't be sent, such as one whose path or domain holds a
/// control character, or a typed cookie whose value can't be written.
#[derive(Debug, thiserror::Error)]
#[error("the `{name}` cookie can't be sent: {reason}")]
pub struct InvalidCookie {
    name: String,
    reason: String,
}

/// Returns the cookie's `Set-Cookie` value.
fn to_header(cookie: &cookie::Cookie<'_>) -> Result<HeaderValue, Error> {
    HeaderValue::try_from(cookie.encoded().to_string()).map_err(|_| {
        Error::internal(InvalidCookie {
            name: cookie.name().to_owned(),
            reason: "it isn't a valid `Set-Cookie` header".to_owned(),
        })
    })
}

/// Returns the cookies a request's `Cookie` headers hold, decoded.
///
/// Malformed pairs and headers that aren't text are skipped.
pub(crate) fn parse(headers: &HeaderMap) -> impl Iterator<Item = cookie::Cookie<'_>> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(cookie::Cookie::split_parse_encoded)
        .filter_map(Result::ok)
}

/// Returns the first value the request sent for the cookie `name`, decoded, as the browser sent it.
pub(crate) fn raw(request: &Request, name: &str) -> Option<String> {
    parse(request.headers())
        .find(|cookie| cookie.name() == name)
        .map(|cookie| cookie.value().to_owned())
}

/// Returns the request cookie's value, decrypted when
/// [`encrypt_cookies`] encrypts it.
pub(crate) fn read(request: &Request, name: &str) -> Option<String> {
    match context::installed().and_then(|context| context.get::<Decrypter>()) {
        Some(decrypter) if decrypter.encrypts(name) => decrypter.read(request, name),
        _ => raw(request, name),
    }
}

/// Decrypts the request's cookies as they're read, for
/// [`encrypt_cookies`].
///
/// It lives in the request's [`Context`](crate::context::Context), on the
/// worker that handles the request. Decrypting on read leaves the cookies
/// nobody reads, such as the session cookie, alone.
pub(crate) struct Decrypter {
    encrypter: ServiceRef<Encrypter>,
    except: Vec<String>,
}

impl Decrypter {
    /// Decrypts every cookie except the named ones.
    #[inline]
    pub(crate) fn new(encrypter: ServiceRef<Encrypter>, except: Vec<String>) -> Self {
        Self { encrypter, except }
    }

    /// Reports whether the cookie `name` is encrypted.
    fn encrypts(&self, name: &str) -> bool {
        !self.except.iter().any(|except| except == name)
    }

    /// Returns the first value sent for the cookie `name` that decrypts.
    fn read(&self, request: &Request, name: &str) -> Option<String> {
        parse(request.headers())
            .filter(|cookie| cookie.name() == name)
            .find_map(|cookie| open(&self.encrypter, name, cookie.value()))
    }
}

/// What a cookie's encryption is bound to, so its value can't move to another cookie.
fn purpose(name: &str) -> Vec<u8> {
    [b"kavi.cookie.", name.as_bytes()].concat()
}

/// Decrypts a cookie's value, or returns `None` when it fails or belongs to another cookie.
fn open(encrypter: &Encrypter, name: &str, value: &str) -> Option<String> {
    let plaintext = encrypter.open(&purpose(name), value).ok()?;
    String::from_utf8(plaintext).ok()
}

/// How [`send`] encrypts the cookies it sends.
pub(crate) struct Sealer<'a> {
    /// The application's encrypter, when `APP_KEY` is set.
    pub(crate) encrypter: Option<&'a Encrypter>,
    /// The names [`encrypt_cookies`] leaves unencrypted, inside it; `None`
    /// outside it, where only encrypted typed cookies are encrypted.
    pub(crate) except: Option<&'a [String]>,
}

impl Sealer<'_> {
    /// Encrypts the cookie's value when its mode asks for it, unless it removes the cookie.
    ///
    /// # Errors
    /// Returns a [`KeyError::Missing`] when an encrypted typed cookie is sent
    /// without `APP_KEY`, or the error encrypting it.
    fn seal(&self, cookie: &mut cookie::Cookie<'static>, mode: Mode) -> Result<(), Error> {
        let removes = cookie.value().is_empty() && cookie.max_age() == Some(Duration::ZERO);
        let encrypts = match mode {
            Mode::Plain => false,
            Mode::Encrypted => true,
            Mode::Default => self
                .except
                .is_some_and(|except| !except.iter().any(|name| name == cookie.name())),
        };
        if removes || !encrypts {
            return Ok(());
        }
        let encrypter = self.encrypter.ok_or_else(|| Error::internal(KeyError::Missing))?;
        let sealed = encrypter
            .seal(&purpose(cookie.name()), cookie.value().as_bytes())
            .map_err(Error::internal)?;
        cookie.set_value(sealed);
        Ok(())
    }
}

/// Owns the cookies queued on a response, in the order they were queued.
///
/// [`http::Extensions`] requires `Clone + Send + Sync`, which this meets.
#[derive(Clone, Default)]
struct Pending(Vec<Cookie>);

/// Queues a cookie on the response, to be sent when the request is finished.
#[inline]
pub(crate) fn queue(response: &mut Response, cookie: Cookie) {
    response
        .extensions_mut()
        .get_or_insert_with(Pending::default)
        .0
        .push(cookie);
}

/// Reports whether the response has cookies queued.
#[inline]
pub(crate) fn has_pending(response: &Response) -> bool {
    response
        .extensions()
        .get::<Pending>()
        .is_some_and(|pending| !pending.0.is_empty())
}

/// Sends the response's queued cookies as `Set-Cookie` headers, encrypted as
/// the sealer and each cookie's mode say.
///
/// Each cookie gets the defaults it doesn't set, and replaces a `Set-Cookie`
/// already on the response, or queued before it, with the same name, path,
/// and domain. Every header is built before any is added.
///
/// # Errors
/// Returns a `500` when a cookie can't be encrypted or sent as a header, or
/// a typed cookie's value can't be written; the response's headers are then
/// unchanged.
pub(crate) fn send(response: &mut Response, defaults: &Defaults, sealer: &Sealer<'_>) -> Result<(), Error> {
    let Some(Pending(queued)) = response.extensions_mut().remove::<Pending>() else {
        return Ok(());
    };
    let mut sent: Vec<(cookie::Cookie<'static>, HeaderValue)> = Vec::with_capacity(queued.len());
    for Cookie {
        inner: mut cookie,
        mode,
        failure,
    } in queued
    {
        if let Some(failure) = failure {
            return Err(Error::internal(InvalidCookie {
                name: cookie.name().to_owned(),
                reason: failure.to_string(),
            }));
        }
        defaults.apply(&mut cookie);
        let id = cookie.clone();
        sealer.seal(&mut cookie, mode)?;
        let header = to_header(&cookie)?;
        sent.retain(|(earlier, _)| !same_cookie(earlier, &id));
        sent.push((id, header));
    }
    let headers = response.headers_mut();
    let retained: Vec<HeaderValue> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter(|value| {
            let existing = value
                .to_str()
                .ok()
                .and_then(|value| cookie::Cookie::parse_encoded(value).ok());
            existing.is_none_or(|existing| !sent.iter().any(|(cookie, _)| same_cookie(cookie, &existing)))
        })
        .cloned()
        .collect();
    headers.remove(SET_COOKIE);
    for value in retained {
        headers.append(SET_COOKIE, value);
    }
    for (_, value) in sent {
        headers.append(SET_COOKIE, value);
    }
    Ok(())
}

/// Sends the cookies still queued when the application finishes the request.
///
/// Encrypted typed cookies are encrypted; every other cookie is sent as it is.
pub(crate) async fn send_remaining(response: &mut Response) -> Result<(), Error> {
    let Some(pending) = response.extensions().get::<Pending>() else {
        return Ok(());
    };
    if pending.0.is_empty() {
        return Ok(());
    }
    let encrypter = if pending.0.iter().any(|cookie| cookie.mode == Mode::Encrypted) {
        context::installed().and_then(|context| context.app().services.built::<Encrypter>().ok())
    } else {
        None
    };
    let sealer = Sealer {
        encrypter: encrypter.as_deref(),
        except: None,
    };
    send(response, &Defaults::current().await, &sealer)
}

/// Reports whether two cookies have the same name, path, and domain, so one replaces the other.
fn same_cookie(cookie: &cookie::Cookie<'_>, other: &cookie::Cookie<'_>) -> bool {
    cookie.name() == other.name() && cookie.path() == other.path() && cookie.domain() == other.domain()
}
