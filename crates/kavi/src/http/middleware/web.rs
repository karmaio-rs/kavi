use crate::{
    dispatch::MiddlewareGroup,
    session::{RequestForgeryOptions, prevent_request_forgery, start_session},
};

use super::cookies;

/// Settings for the [`web`] group.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct WebOptions {
    forgery: RequestForgeryOptions,
}

impl WebOptions {
    /// Starts from the default settings, which check every path for forgery.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the settings of the group's [`prevent_request_forgery`].
    pub fn forgery(mut self, options: RequestForgeryOptions) -> Self {
        self.forgery = options;
        self
    }
}

/// The middleware for routes that browsers visit: queued cookies, the
/// session, and CSRF protection, in that order.
///
/// ```rust
/// use kavi::{
///     Application,
///     http::middleware::{WebOptions, web},
///     session::RequestForgeryOptions,
/// };
///
/// let configuration = Application::configure().with_routing(|routing, _config| {
///     let options = WebOptions::new().forgery(RequestForgeryOptions::new().except(["webhooks/*"]));
///     routing.web_middleware(web(options));
///     Ok(())
/// });
/// ```
///
/// [`cookies`] needs the application's cookie
/// [`Processor`](crate::http::cookies::Processor), so register one as a
/// service; the application doesn't start without it. Available with the
/// `session` feature.
pub fn web(options: WebOptions) -> MiddlewareGroup {
    MiddlewareGroup::new()
        .with(cookies)
        .with(start_session)
        .with(prevent_request_forgery(options.forgery))
}
