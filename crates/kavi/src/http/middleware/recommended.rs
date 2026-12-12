use std::time::Duration;

use crate::dispatch::MiddlewareGroup;

use super::{
    METHOD_OVERRIDE, ProxyOptions, RequestIdOptions, SecureHeadersOptions, body_limit, method_override, request_id,
    request_timeout, secure_headers, trusted_proxies,
};
use crate::http::body::DEFAULT_BODY_LIMIT;

/// Settings for Kavi's recommended application stack.
#[must_use]
pub struct DefaultsOptions {
    proxies: Option<ProxyOptions>,
    body_limit: usize,
    timeout: Duration,
}

impl Default for DefaultsOptions {
    fn default() -> Self {
        Self {
            proxies: None,
            body_limit: DEFAULT_BODY_LIMIT,
            timeout: Duration::from_secs(30),
        }
    }
}

impl DefaultsOptions {
    /// Starts from the recommended settings.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Accepts forwarding metadata from these proxies, before everything else.
    pub fn trust_proxies(mut self, proxies: ProxyOptions) -> Self {
        self.proxies = Some(proxies);
        self
    }

    /// Sets the default body limit, which routes may replace.
    pub fn body_limit(mut self, limit: usize) -> Self {
        self.body_limit = limit;
        self
    }

    /// Sets the default request timeout, which routes may replace.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Kavi's recommended application stack, for the application to place and edit.
///
/// In order: `trusted_proxies` (only when [`DefaultsOptions::trust_proxies`]
/// names some), `request_id`, `secure_headers` with the default preset,
/// `method_override` reading [`METHOD_OVERRIDE`], and the exclusive
/// `body_limit` (2 MiB) and `request_timeout` (30 s), which become defaults for
/// every route chain. CORS isn't included, because it needs the application's
/// origins.
///
/// ```rust
/// use kavi::{Application, http::middleware::{DefaultsOptions, defaults, method_override}};
///
/// let configuration = Application::configure().with_middleware(|stack, _config| {
///     stack.push(defaults(DefaultsOptions::new()));
///     stack.remove::<method_override>()?;
///     Ok(())
/// });
/// ```
pub fn defaults(options: DefaultsOptions) -> MiddlewareGroup {
    let mut group = MiddlewareGroup::new();
    if let Some(proxies) = options.proxies {
        group = group.with(trusted_proxies(proxies));
    }
    group
        .with(request_id(RequestIdOptions::default()))
        .with(secure_headers(SecureHeadersOptions::default()))
        .with(method_override(METHOD_OVERRIDE))
        .with(body_limit(options.body_limit))
        .with(request_timeout(options.timeout))
}
