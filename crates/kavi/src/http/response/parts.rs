//! Adjusting the status, headers, and cookies of any response.

use std::error::Error as StdError;

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

#[cfg(feature = "cookies")]
use crate::http::cookie::{Cookie, Removal};
use crate::{
    Error,
    http::{Response, response::IntoResponse},
};

/// Adjusts the status, headers, and cookies of any response.
///
/// Implemented for every [`IntoResponse`] type. Each method returns a
/// [`WithParts`], which keeps the original type and offers the same methods,
/// so calls chain:
///
/// ```rust
/// use kavi::http::{Created, IntoResponse, ResponseExt, StatusCode, header};
///
/// let response = Created("post")
///     .with_header(header::LOCATION, "/posts/42")
///     .with_header("x-trace", "abc")
///     .into_response();
/// assert_eq!(response.status(), StatusCode::CREATED);
/// assert_eq!(response.headers()["x-trace"], "abc");
/// ```
///
/// An invalid status, header name, or header value doesn't panic. It becomes
/// an [`Error`] that the application's [`crate::error::ErrorHandler`] reports and
/// renders when a controller or middleware returns the response.
pub trait ResponseExt: IntoResponse + Sized {
    /// Sets the response's status, as a `(StatusCode, T)` tuple does.
    fn with_status<S>(self, status: S) -> WithParts<Self>
    where
        S: TryInto<StatusCode>,
        S::Error: StdError + 'static,
    {
        WithParts::new(self).with_status(status)
    }

    /// Sets a header, replacing any existing values of the same name.
    fn with_header<K, V>(self, name: K, value: V) -> WithParts<Self>
    where
        K: TryInto<HeaderName>,
        K::Error: StdError + 'static,
        V: TryInto<HeaderValue>,
        V::Error: StdError + 'static,
    {
        WithParts::new(self).with_header(name, value)
    }

    /// Sets several headers, each replacing any existing values of its name.
    fn with_headers<I, K, V>(self, headers: I) -> WithParts<Self>
    where
        I: IntoIterator<Item = (K, V)>,
        K: TryInto<HeaderName>,
        K::Error: StdError + 'static,
        V: TryInto<HeaderValue>,
        V::Error: StdError + 'static,
    {
        WithParts::new(self).with_headers(headers)
    }

    /// Sends a cookie with the response: a value of a type deriving
    /// [`Cookie`](macro@crate::http::cookie::Cookie), a `(name, value)` pair,
    /// or a [`Cookie`](struct@Cookie) with attributes.
    ///
    /// It replaces a cookie the response already sends with the same name,
    /// path, and domain. Available with the `cookies` feature.
    #[cfg(feature = "cookies")]
    fn with_cookie(self, cookie: impl Into<Cookie>) -> WithParts<Self> {
        WithParts::new(self).with_cookie(cookie)
    }

    /// Removes a browser cookie by sending an expired one.
    ///
    /// A name uses the default path and domain. To match a cookie set with
    /// another path or domain, pass a [`Cookie`](struct@Cookie) with them, or
    /// a typed cookie's [`removal`](crate::http::cookie::TypedCookie::removal),
    /// which has them. Available with the `cookies` feature.
    #[cfg(feature = "cookies")]
    fn without_cookie(self, cookie: impl Into<Removal>) -> WithParts<Self> {
        WithParts::new(self).without_cookie(cookie)
    }

    /// Flashes a value to the session for the next request, as
    /// [`Redirect::with`](crate::http::Redirect::with) does, for a response
    /// that leads to another page without being a redirect.
    ///
    /// A value that can't be serialized as JSON, or a request without a
    /// session, fails the response with a `500`. Available with the `session`
    /// feature.
    #[cfg(feature = "session")]
    fn with(self, key: impl Into<String>, value: impl serde::Serialize) -> WithParts<Self> {
        WithParts::new(self).with(key, value)
    }
}

impl<T: IntoResponse> ResponseExt for T {}

/// A response with an adjusted status, headers, or cookies.
///
/// Built by [`ResponseExt`]. The adjustments apply when the response is
/// converted, after the wrapped value converts. The first invalid adjustment
/// is kept as an [`Error`] and returned from
/// [`IntoResponse::into_outcome`] in place of the response.
#[derive(Debug)]
#[must_use]
pub struct WithParts<T> {
    inner: T,
    status: Option<StatusCode>,
    headers: HeaderMap,
    #[cfg(feature = "cookies")]
    cookies: Vec<Cookie>,
    #[cfg(feature = "session")]
    flash: Vec<(String, serde_json::Value)>,
    failure: Option<Error>,
}

impl<T> WithParts<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            status: None,
            headers: HeaderMap::new(),
            #[cfg(feature = "cookies")]
            cookies: Vec::new(),
            #[cfg(feature = "session")]
            flash: Vec::new(),
            failure: None,
        }
    }

    fn fail(&mut self, error: impl StdError + 'static) {
        if self.failure.is_none() {
            self.failure = Some(Error::internal(error));
        }
    }

    /// Sets the response's status, as a `(StatusCode, T)` tuple does.
    pub fn with_status<S>(mut self, status: S) -> Self
    where
        S: TryInto<StatusCode>,
        S::Error: StdError + 'static,
    {
        match status.try_into() {
            Ok(status) => self.status = Some(status),
            Err(error) => self.fail(error),
        }
        self
    }

    /// Sets a header, replacing any existing values of the same name.
    pub fn with_header<K, V>(mut self, name: K, value: V) -> Self
    where
        K: TryInto<HeaderName>,
        K::Error: StdError + 'static,
        V: TryInto<HeaderValue>,
        V::Error: StdError + 'static,
    {
        match (name.try_into(), value.try_into()) {
            (Ok(name), Ok(value)) => {
                self.headers.insert(name, value);
            }
            (Err(error), _) => self.fail(error),
            (_, Err(error)) => self.fail(error),
        }
        self
    }

    /// Sets several headers, each replacing any existing values of its name.
    pub fn with_headers<I, K, V>(self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: TryInto<HeaderName>,
        K::Error: StdError + 'static,
        V: TryInto<HeaderValue>,
        V::Error: StdError + 'static,
    {
        headers
            .into_iter()
            .fold(self, |parts, (name, value)| parts.with_header(name, value))
    }

    /// Sends a cookie with the response, as [`ResponseExt::with_cookie`] does.
    #[cfg(feature = "cookies")]
    pub fn with_cookie(mut self, cookie: impl Into<Cookie>) -> Self {
        self.cookies.push(cookie.into());
        self
    }

    /// Removes a browser cookie, as [`ResponseExt::without_cookie`] does.
    #[cfg(feature = "cookies")]
    pub fn without_cookie(self, cookie: impl Into<Removal>) -> Self {
        self.with_cookie(Cookie::from(cookie.into()))
    }

    /// Flashes a value to the session for the next request.
    #[cfg(feature = "session")]
    pub fn with(mut self, key: impl Into<String>, value: impl serde::Serialize) -> Self {
        match serde_json::to_value(value) {
            Ok(value) => self.flash.push((key.into(), value)),
            Err(error) => self.fail(error),
        }
        self
    }

    /// Applies the adjustments to a converted response.
    fn apply(
        status: Option<StatusCode>,
        headers: HeaderMap,
        #[cfg(feature = "cookies")] cookies: Vec<Cookie>,
        mut response: Response,
    ) -> Response {
        if let Some(status) = status {
            response = super::override_status(response, status);
        }
        let mut name = None;
        for (next, value) in headers {
            if let Some(next) = next {
                response.headers_mut().remove(&next);
                name = Some(next);
            }
            if let Some(name) = &name {
                response.headers_mut().append(name.clone(), value);
            }
        }
        #[cfg(feature = "cookies")]
        for cookie in cookies {
            crate::http::cookie::queue(&mut response, cookie);
        }
        response
    }

    /// Adds flashed values to the response, for the boundary to flash.
    #[cfg(feature = "session")]
    fn apply_flash(flash: Vec<(String, serde_json::Value)>, mut response: Response) -> Response {
        if !flash.is_empty() {
            response
                .extensions_mut()
                .get_or_insert_default::<crate::http::session::flash::Flash>()
                .0
                .extend(flash);
        }
        response
    }
}

impl<T: IntoResponse> IntoResponse for WithParts<T> {
    fn into_response(self) -> Response {
        match self.into_outcome() {
            Ok(response) => response,
            Err(error) => error.into_response(),
        }
    }

    fn into_outcome(self) -> Result<Response, Error> {
        let Self {
            inner,
            status,
            headers,
            #[cfg(feature = "cookies")]
            cookies,
            #[cfg(feature = "session")]
            flash,
            failure,
        } = self;
        if let Some(failure) = failure {
            return Err(failure);
        }
        let response = inner.into_outcome()?;
        let response = Self::apply(
            status,
            headers,
            #[cfg(feature = "cookies")]
            cookies,
            response,
        );
        #[cfg(feature = "session")]
        let response = Self::apply_flash(flash, response);
        Ok(response)
    }
}
