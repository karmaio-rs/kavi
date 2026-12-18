use crate::{
    dispatch::MiddlewareGroup,
    http::session::{RequestForgeryOptions, prevent_request_forgery, start_session},
};

use crate::http::cookie::{CookieOptions, encrypt_cookies};

/// Settings for the [`web`] group.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct WebOptions {
    cookies: CookieOptions,
    forgery: RequestForgeryOptions,
}

impl WebOptions {
    /// Starts from the default settings, which encrypt every cookie and check
    /// every path for forgery.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the settings of the group's [`encrypt_cookies`].
    pub fn cookies(mut self, options: CookieOptions) -> Self {
        self.cookies = options;
        self
    }

    /// Replaces the settings of the group's [`prevent_request_forgery`].
    pub fn forgery(mut self, options: RequestForgeryOptions) -> Self {
        self.forgery = options;
        self
    }
}

/// The middleware for routes that browsers visit: cookie encryption, the
/// session, and CSRF protection, in that order.
///
/// ```rust
/// use kavi::{
///     Application,
///     http::{
///         cookie::CookieOptions,
///         middleware::{WebOptions, web},
///         session::RequestForgeryOptions,
///     },
/// };
///
/// let configuration = Application::configure().with_routing(|routing, _config| {
///     let options = WebOptions::new()
///         .cookies(CookieOptions::new().except(["theme"]))
///         .forgery(RequestForgeryOptions::new().except(["webhooks/*"]));
///     routing.web_middleware(web(options));
///     Ok(())
/// });
/// ```
///
/// [`encrypt_cookies`] needs the application's
/// [`Encrypter`](crate::crypt::Encrypter), which `APP_KEY` sets up; the
/// application doesn't start without it. Available with the `session` feature.
pub fn web(options: WebOptions) -> MiddlewareGroup {
    MiddlewareGroup::new()
        .with(encrypt_cookies(options.cookies))
        .with(start_session)
        .with(prevent_request_forgery(options.forgery))
}
