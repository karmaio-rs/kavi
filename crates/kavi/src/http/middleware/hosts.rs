use crate::{
    Error,
    config::AppConfig,
    dispatch::Next,
    http::{Request, RequestExt, Response, StatusCode},
};

/// The hosts [`trusted_hosts`] accepts requests for.
///
/// The default trusts the host in `APP_URL` and its subdomains.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct HostsOptions {
    hosts: Hosts,
}

#[derive(Clone, Debug, Default)]
enum Hosts {
    #[default]
    AppUrl,
    Only(Vec<String>),
    Any,
}

impl HostsOptions {
    /// Trusts the host in `APP_URL` and its subdomains. This is the default.
    #[inline]
    pub fn app_url() -> Self {
        Self::default()
    }

    /// Trusts only these hosts.
    ///
    /// Each host is a name such as `example.com`, or `*.example.com` for
    /// every subdomain of `example.com` but not `example.com` itself. `*`
    /// trusts any host. Names are compared without regard to letter case.
    pub fn only<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let hosts: Vec<String> = hosts.into_iter().map(Into::into).collect();
        if hosts.iter().any(|host| host == "*") {
            return Self { hosts: Hosts::Any };
        }
        Self {
            hosts: Hosts::Only(hosts.into_iter().map(|host| host.to_ascii_lowercase()).collect()),
        }
    }

    fn trusts(&self, host: &str, app_host: &str) -> bool {
        match &self.hosts {
            Hosts::Any => true,
            Hosts::Only(hosts) => hosts.iter().any(|pattern| matches(pattern, host)),
            Hosts::AppUrl => host.eq_ignore_ascii_case(app_host) || is_subdomain(host, app_host),
        }
    }
}

/// Rejects requests for hosts the application isn't served at, with a
/// `400 Bad Request`.
///
/// Absolute URLs, such as a request's [`url`](RequestExt::url) or links to
/// routes on another domain, are built from the host a request was made to.
/// Without this check, a request with a forged `Host` could make those URLs
/// point at another site.
///
/// The checked host is the request's origin host, so register this after
/// [`trusted_proxies`](super::trusted_proxies), which may take it from a
/// trusted `Forwarded` element. [`defaults`](super::defaults) includes it
/// with [`HostsOptions::app_url`]; change the hosts with
/// [`DefaultsOptions::trust_hosts`](super::DefaultsOptions::trust_hosts).
///
/// Nothing is checked in the `local` and `testing` environments, or when the
/// options trust `*`. A request without a host is rejected.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn trusted_hosts(
    app: &AppConfig,
    request: &mut Request,
    next: Next<'_>,
    options: &HostsOptions,
) -> Result<Response, Error> {
    let off = app.env.is_local() || app.env.is_testing() || matches!(options.hosts, Hosts::Any);
    if !off {
        let app_host = app.url.host().unwrap_or_default();
        let host = request.host().unwrap_or_default();
        if !options.trusts(host, app_host) {
            let host = host.to_ascii_lowercase();
            return Err(Error::message(StatusCode::BAD_REQUEST, "Bad request.").context(format!(
                "the host `{host}` isn't trusted; set APP_URL or the trusted hosts"
            )));
        }
    }
    Ok(next.run(request).await)
}

/// Matches `host` against `example.com` or `*.example.com`.
fn matches(pattern: &str, host: &str) -> bool {
    pattern.strip_prefix("*.").map_or_else(
        || host.eq_ignore_ascii_case(pattern),
        |parent| is_subdomain(host, parent),
    )
}

/// Returns whether `host` is a strict subdomain of `parent`.
fn is_subdomain(host: &str, parent: &str) -> bool {
    let Some(prefix_len) = host.len().checked_sub(parent.len()) else {
        return false;
    };
    let bytes = host.as_bytes();
    !parent.is_empty()
        && prefix_len >= 2
        && bytes[prefix_len - 1] == b'.'
        && bytes[prefix_len..].eq_ignore_ascii_case(parent.as_bytes())
}
