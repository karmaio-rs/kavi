//! Built-in HTTP middleware, each an [`macro@crate::middleware`] function.
//!
//! Configuration is a parameter: plain values, or `*Options` types whose
//! validating builders return `Result` inside the configuration hooks.
//! [`defaults`] bundles Kavi's recommended application stack for the
//! application to place and edit.
//!
//! Register origin and rewrite policies on the application stack, before
//! routing. Hard body limits reject known oversized requests and tighten
//! streaming body ceilings, including the ceiling a body loads under when
//! input is read. [`trim_strings`] and [`empty_strings_to_null`] normalise
//! input as it's read, without reading the body themselves.
//! Dispatch concurrency ends when a response is produced, independently of body
//! transmission and connection admission.

mod cache;
#[cfg(feature = "cookies")]
mod cookie_encryption;
mod cross_origin;
mod hosts;
mod input;
mod limits;
mod proxy;
mod recommended;
mod request_ids;
mod rewrite;
mod security;
mod timeout;
#[cfg(feature = "session")]
mod web;

pub use crate::http::body::BodyLimitExceeded;
pub use cache::{CacheOptions, cache_headers};
#[cfg(feature = "cookies")]
pub use cookie_encryption::{CookieOptions, encrypt_cookies};
pub use cross_origin::{CorsOptions, CorsOptionsBuilder, CorsOptionsError, cors};
pub use hosts::{HostsOptions, trusted_hosts};
#[cfg(feature = "session")]
pub(crate) use input::PASSWORDS;
pub use input::{EmptyStringOptions, TrimOptions, empty_strings_to_null, trim_strings};
pub use limits::{ConcurrencyOptions, body_limit, concurrency_limit};
pub use proxy::{ProxyOptions, trusted_proxies};
pub use recommended::{DefaultsOptions, defaults};
pub use request_ids::{RequestIdOptions, request_id};
pub use rewrite::{METHOD_OVERRIDE, method_override, normalize_path};
pub use security::{
    ContentTypeOptions, FrameOptions, ReferrerPolicy, SecureHeadersOptions, SecureHeadersOptionsBuilder,
    SecureHeadersOptionsError, secure_headers,
};
pub use timeout::{RequestTimedOut, request_timeout};
#[cfg(feature = "session")]
pub use web::{WebOptions, web};
