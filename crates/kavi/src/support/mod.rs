//! Shared implementation helpers for Kavi, and optional components built on its public API.

pub(crate) mod duration;
mod embed;
pub(crate) mod inflect;
pub(crate) mod serde;
#[cfg(feature = "server")]
pub mod server;

pub use embed::Embedded;
