use jiff::SignedDuration;

use crate::dispatch::MiddlewareGroup;

use super::{
    EmptyStringOptions, HostsOptions, METHOD_OVERRIDE, ProxyOptions, RequestIdOptions, SecureHeadersOptions,
    TrimOptions, body_limit, empty_strings_to_null, method_override, request_id, request_timeout, secure_headers,
    trim_strings, trusted_hosts, trusted_proxies,
};
use crate::http::body::DEFAULT_BODY_LIMIT;

/// Settings for Kavi's recommended application stack.
#[must_use]
pub struct DefaultsOptions {
    proxies: Option<ProxyOptions>,
    hosts: HostsOptions,
    body_limit: usize,
    timeout: SignedDuration,
}

impl Default for DefaultsOptions {
    fn default() -> Self {
        Self {
            proxies: None,
            hosts: HostsOptions::app_url(),
            body_limit: DEFAULT_BODY_LIMIT,
            timeout: SignedDuration::from_secs(30),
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

    /// Trusts only these hosts, instead of the host in `APP_URL` and its subdomains.
    ///
    /// Each host is a name such as `example.com`, or `*.example.com` for every
    /// subdomain; `*` trusts any host. See [`trusted_hosts`].
    pub fn trust_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.hosts = HostsOptions::only(hosts);
        self
    }

    /// Sets the default body limit, which routes may replace.
    pub fn body_limit(mut self, limit: usize) -> Self {
        self.body_limit = limit;
        self
    }

    /// Sets the default request timeout, which routes may replace.
    pub fn request_timeout(mut self, timeout: SignedDuration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Kavi's recommended application stack, for the application to place and edit.
///
/// In order: `trusted_proxies` (only when [`DefaultsOptions::trust_proxies`]
/// names some), `request_id`, `secure_headers` with the default preset,
/// `trusted_hosts` (the `APP_URL` host and its subdomains, unless
/// [`DefaultsOptions::trust_hosts`] names others), `method_override` reading
/// [`METHOD_OVERRIDE`] and the `_method` form field, `trim_strings` and
/// `empty_strings_to_null` with their default options, and the exclusive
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
        .with(trusted_hosts(options.hosts))
        .with(method_override(METHOD_OVERRIDE))
        .with(trim_strings(TrimOptions::new()))
        .with(empty_strings_to_null(EmptyStringOptions::new()))
        .with(body_limit(options.body_limit))
        .with(request_timeout(options.timeout))
}
