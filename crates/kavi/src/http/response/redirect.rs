//! Redirects to paths, URLs, routes, and back to the previous page.

use http::{
    HeaderValue, StatusCode,
    header::{LOCATION, REFERER},
};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::Serialize;

use crate::{
    Error,
    dispatch::Controller,
    http::{
        Body, Request, RequestExt, Response, Uri,
        query::Addition,
        response::{IntoResponse, Pending},
    },
    routing::RouteArgs,
};

/// Characters encoded in a fragment.
const FRAGMENT: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'`');

/// A redirect to another location, with a `302 Found` status by default.
///
/// ```rust
/// use kavi::http::Redirect;
///
/// let to_checkout = Redirect::to("https://pay.example.com/checkout");
/// let moved = Redirect::to("/new-home").permanent();
/// let see_other = Redirect::to("/orders").status(303);
/// let tabbed = Redirect::to("/posts/42").with_query([("tab", "comments")]).with_fragment("reply");
/// ```
///
/// Building a redirect never fails. An invalid location, status, or query
/// becomes an [`Error`] that the application's [`crate::ErrorHandler`]
/// reports and renders when a controller or middleware returns the redirect.
#[derive(Debug)]
#[must_use]
pub struct Redirect {
    target: Target,
    status: StatusCode,
    query: Option<Addition>,
    fragment: Option<String>,
    #[cfg(feature = "session")]
    flash: Vec<(String, serde_json::Value)>,
    #[cfg(feature = "session")]
    with_input: bool,
    failure: Option<Error>,
}

#[derive(Debug)]
enum Target {
    To(String),
    Back,
}

impl Redirect {
    fn new(target: Target) -> Self {
        Self {
            target,
            status: StatusCode::FOUND,
            query: None,
            fragment: None,
            #[cfg(feature = "session")]
            flash: Vec::new(),
            #[cfg(feature = "session")]
            with_input: false,
            failure: None,
        }
    }

    /// Redirects to a path or a full URL.
    pub fn to(location: impl Into<String>) -> Self {
        Self::new(Target::To(location.into()))
    }

    /// Redirects to the route `controller` handles, filling its parameters
    /// as [`crate::url::route`] does.
    pub fn route<C: Controller>(controller: C, args: impl RouteArgs<C::Params>) -> Self {
        match crate::url::route(controller, args) {
            Ok(uri) => Self::to(uri.to_string()),
            Err(error) => {
                let mut redirect = Self::to("/");
                redirect.failure = Some(error);
                redirect
            }
        }
    }

    /// Redirects back to the page the request came from.
    ///
    /// The previous page is the request's `Referer` when it is on the
    /// request's own origin, then, with the `session` feature, the session's
    /// previous URL, and `/` otherwise, so a forged `Referer` can't send the
    /// user to another site. The location is chosen when the controller or
    /// middleware returning the redirect finishes.
    pub fn back() -> Self {
        Self::new(Target::Back)
    }

    /// Sets the status, such as `303` or [`StatusCode::TEMPORARY_REDIRECT`].
    pub fn status<S>(mut self, status: S) -> Self
    where
        S: TryInto<StatusCode>,
        S::Error: std::error::Error + 'static,
    {
        match status.try_into() {
            Ok(status) => self.status = status,
            Err(error) => self.fail(Error::internal(error)),
        }
        self
    }

    /// Makes the redirect permanent, with `301 Moved Permanently`.
    pub fn permanent(self) -> Self {
        self.status(StatusCode::MOVED_PERMANENTLY)
    }

    /// Adds query parameters, replacing any of the same names in the location.
    ///
    /// The parameters may be a map, a struct, or a list of key-value pairs.
    pub fn with_query(mut self, query: impl Serialize) -> Self {
        match Addition::new(query) {
            Ok(addition) => self.query = Some(addition),
            Err(error) => self.fail(error),
        }
        self
    }

    /// Sets the fragment, such as `reply` or `#reply` for `#reply`, replacing
    /// any in the location. Spaces and non-ASCII characters are
    /// percent-encoded.
    pub fn with_fragment(mut self, fragment: impl Into<String>) -> Self {
        let mut fragment = fragment.into();
        if fragment.starts_with('#') {
            fragment.remove(0);
        }
        self.fragment = Some(fragment);
        self
    }

    /// Flashes a value to the session for the next request, such as a status
    /// message for the page the redirect leads to.
    ///
    /// ```rust
    /// use kavi::http::Redirect;
    ///
    /// let saved = Redirect::back().with("status", "Profile updated!");
    /// ```
    ///
    /// A value that can't be serialized as JSON, or a request without a
    /// session, fails the redirect with a `500`. Available with the `session`
    /// feature.
    #[cfg(feature = "session")]
    pub fn with(mut self, key: impl Into<String>, value: impl Serialize) -> Self {
        match serde_json::to_value(value) {
            Ok(value) => self.flash.push((key.into(), value)),
            Err(error) => self.fail(Error::internal(error)),
        }
        self
    }

    /// Flashes the request's input to the session as old input, which the
    /// next page reads with [`RequestExt::old`](crate::http::RequestExt::old).
    ///
    /// The input is the form or JSON body the controller already read, as
    /// the client sent it. Uploaded files and the top-level `password`,
    /// `password_confirmation`, and `current_password` fields are never
    /// flashed, nor the paths given to
    /// [`Configuration::dont_flash`](crate::foundation::Configuration::dont_flash).
    /// A body nothing read flashes nothing. Available with the `session`
    /// feature.
    #[cfg(feature = "session")]
    pub fn with_input(mut self) -> Self {
        self.with_input = true;
        self
    }

    /// Returns the redirect's status.
    #[inline]
    pub fn status_code(&self) -> StatusCode {
        self.status
    }

    fn fail(&mut self, error: Error) {
        if self.failure.is_none() {
            self.failure = Some(error);
        }
    }
}

impl IntoResponse for Redirect {
    fn into_response(self) -> Response {
        match self.into_outcome() {
            Ok(response) => response,
            Err(error) => error.into_response(),
        }
    }

    fn into_outcome(self) -> Result<Response, Error> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        #[cfg(feature = "session")]
        let (flash, with_input) = (self.flash, self.with_input);
        let response = match self.target {
            Target::To(location) => respond(
                self.status,
                &locate(&location, self.query.as_ref(), self.fragment.as_deref()),
            ),
            Target::Back => {
                let mut response = placeholder(self.status);
                response.extensions_mut().insert(Pending::Back(Back {
                    status: self.status,
                    query: self.query,
                    fragment: self.fragment,
                }));
                Ok(response)
            }
        };
        #[cfg(feature = "session")]
        let response = response.map(|mut response| {
            if !flash.is_empty() {
                response.extensions_mut().insert(crate::session::flash::Flash(flash));
            }
            if with_input {
                response.extensions_mut().insert(crate::session::flash::FlashInput);
            }
            response
        });
        response
    }
}

/// A redirect back, waiting for the request that chooses its location.
#[derive(Clone, Debug)]
pub(crate) struct Back {
    status: StatusCode,
    query: Option<Addition>,
    fragment: Option<String>,
}

impl Back {
    /// Builds the redirect from the request's same-origin `Referer`.
    pub(crate) fn complete(self, request: &Request) -> Result<Response, Error> {
        let previous = previous_page(request)
            .or_else(session_previous_page)
            .unwrap_or_else(|| "/".to_owned());
        respond(
            self.status,
            &locate(&previous, self.query.as_ref(), self.fragment.as_deref()),
        )
    }
}

/// The path and query of the request's `Referer`, when it is on the request's origin.
fn previous_page(request: &Request) -> Option<String> {
    let referer: Uri = request.headers().get(REFERER)?.to_str().ok()?.parse().ok()?;
    let path = referer.path_and_query().map_or("/", |path| path.as_str());
    let same_origin = match referer.authority() {
        Some(authority) => {
            let origin = request.origin()?;
            referer.scheme() == origin.scheme() && Some(authority) == origin.authority()
        }
        None => true,
    };
    (same_origin && is_local_path(path)).then(|| path.to_owned())
}

/// Returns whether `path` stays on this origin as a `Location`.
///
/// Browsers read a location starting with `//`, or `/\`, as another host,
/// even when it came from a URL on this origin, such as
/// `https://example.com//evil.test/`.
fn is_local_path(path: &str) -> bool {
    path.starts_with('/') && !path.starts_with("//") && !path.starts_with("/\\")
}

/// The path and query of the session's previous URL, which the session recorded on this origin.
#[cfg(feature = "session")]
fn session_previous_page() -> Option<String> {
    let previous: Uri = crate::session::Session::current()?.previous_url()?.parse().ok()?;
    let path = previous.path_and_query()?.as_str();
    is_local_path(path).then(|| path.to_owned())
}

#[cfg(not(feature = "session"))]
fn session_previous_page() -> Option<String> {
    None
}

/// Applies a query addition and a fragment to a location.
fn locate(location: &str, query: Option<&Addition>, fragment: Option<&str>) -> String {
    let (rest, existing_fragment) = match location.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (location, None),
    };
    let (path, existing_query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    let mut location = path.to_owned();
    let query = match query {
        Some(query) => Some(query.apply(existing_query)),
        None => existing_query.map(str::to_owned),
    };
    if let Some(query) = query.filter(|query| !query.is_empty()) {
        location.push('?');
        location.push_str(&query);
    }
    match fragment {
        Some(fragment) => {
            location.push('#');
            location.extend(utf8_percent_encode(fragment, FRAGMENT));
        }
        None => {
            if let Some(fragment) = existing_fragment {
                location.push('#');
                location.push_str(fragment);
            }
        }
    }
    location
}

fn respond(status: StatusCode, location: &str) -> Result<Response, Error> {
    let location = HeaderValue::from_str(location).map_err(Error::internal)?;
    let mut response = placeholder(status);
    response.headers_mut().insert(LOCATION, location);
    Ok(response)
}

fn placeholder(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}
