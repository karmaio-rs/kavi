use std::net::IpAddr;

use crate::{
    Error,
    dispatch::Next,
    http::{MetadataError, Request, Response, apply_forwarded},
};

/// The peers [`trusted_proxies`] accepts forwarding metadata from.
pub struct ProxyOptions {
    trusted: Box<dyn Fn(IpAddr) -> bool>,
}

impl ProxyOptions {
    /// Trusts the peers `trusted` accepts.
    ///
    /// No proxies are implicitly trusted, including loopback.
    pub fn new(trusted: impl Fn(IpAddr) -> bool + 'static) -> Self {
        Self {
            trusted: Box::new(trusted),
        }
    }

    /// Applies trusted forwarding metadata without running a middleware chain.
    ///
    /// Captures initial origin metadata when absent. An unknown or untrusted peer
    /// causes forwarding headers to be ignored. Each accepted element supplies its
    /// own scheme and authority; omitted values stay unknown. Parsing failure
    /// leaves existing metadata unchanged. Read results through RequestExt.
    /// Capture original metadata before request rewriting.
    ///
    /// # Errors
    /// Returns MetadataError for malformed trusted fields or an invalid base origin.
    #[inline]
    pub fn apply(&self, request: &mut Request) -> Result<(), MetadataError> {
        apply_forwarded(request, &self.trusted)
    }
}

/// Applies RFC 7239 Forwarded metadata through an explicitly trusted proxy chain.
///
/// Traversal starts at the socket peer and follows rightmost elements until the
/// first untrusted, unknown, or obfuscated node. Values to its left cannot
/// affect the origin. Each trusted proxy must append or replace its own element
/// correctly and protect its connection to Kavi. Nonstandard X-Forwarded fields
/// are ignored because they cannot be correlated reliably with RFC 7239
/// elements. Register before routing and origin consumers. Socket facts and the
/// request URI remain unchanged.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn trusted_proxies(request: &mut Request, next: Next<'_>, options: &ProxyOptions) -> Result<Response, Error> {
    options.apply(request)?;
    Ok(next.run(request).await)
}
