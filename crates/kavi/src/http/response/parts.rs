//! Adjusting the status, headers, and cookies of any response.

use std::error::Error as StdError;

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

#[cfg(feature = "cookies")]
use crate::http::cookies::{RemovalCookie, ResponseCookie};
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
/// an [`Error`] that the application's [`crate::ErrorHandler`] reports and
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

    /// Queues a cookie for [`cookies`](crate::http::middleware::cookies) to emit.
    ///
    /// Available with the `cookies` feature.
    #[cfg(feature = "cookies")]
    fn with_cookie(self, cookie: impl Into<ResponseCookie<'static>>) -> WithParts<Self> {
        WithParts::new(self).with_cookie(cookie)
    }

    /// Queues the removal of a cookie for
    /// [`cookies`](crate::http::middleware::cookies) to emit.
    ///
    /// Available with the `cookies` feature.
    #[cfg(feature = "cookies")]
    fn without_cookie(self, cookie: impl Into<RemovalCookie<'static>>) -> WithParts<Self> {
        WithParts::new(self).without_cookie(cookie)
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
    cookies: Vec<ResponseCookie<'static>>,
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

    /// Queues a cookie for [`cookies`](crate::http::middleware::cookies) to emit.
    #[cfg(feature = "cookies")]
    pub fn with_cookie(mut self, cookie: impl Into<ResponseCookie<'static>>) -> Self {
        self.cookies.push(cookie.into());
        self
    }

    /// Queues the removal of a cookie for
    /// [`cookies`](crate::http::middleware::cookies) to emit.
    #[cfg(feature = "cookies")]
    pub fn without_cookie(self, cookie: impl Into<RemovalCookie<'static>>) -> Self {
        self.with_cookie(ResponseCookie::from(cookie.into()))
    }

    /// Applies the adjustments to a converted response.
    fn apply(
        status: Option<StatusCode>,
        headers: HeaderMap,
        #[cfg(feature = "cookies")] cookies: Vec<ResponseCookie<'static>>,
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
            crate::http::cookies::queue_cookie(&mut response, cookie);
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
            failure,
        } = self;
        if let Some(failure) = failure {
            return Err(failure);
        }
        let response = inner.into_outcome()?;
        Ok(Self::apply(
            status,
            headers,
            #[cfg(feature = "cookies")]
            cookies,
            response,
        ))
    }
}
