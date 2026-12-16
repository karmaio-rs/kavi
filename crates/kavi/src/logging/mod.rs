//! Structured logging through `tracing`.
//!
//! Kavi has no logging API of its own: write log lines with `tracing`'s
//! macros, and add `tracing` to the application's dependencies. Every crate
//! that logs through `tracing`, or through `log`, writes to the same channels
//! in the same format.
//!
//! ```rust
//! # let (post_id, user_id) = (42, 7);
//! tracing::info!(post.id = post_id, user.id = user_id, "Post published");
//! ```
//!
//! [`crate::foundation::Configuration::run`] installs the subscriber from the
//! [`Logging`] section: the level, the format (`text` or `json`), and the
//! channels (`stderr`, `stdout`, and `daily` files). A line written during a
//! request carries the request's ID, client IP, method, path, and route, and
//! every value set with [`crate::context::Context::set_value`], without a span:
//!
//! ```text
//! 2026-12-16T09:12:01.512309Z  INFO request{id="5f1c-…" ip="203.0.113.5" method="POST" path="/posts/42/publish" route="/posts/{post}/publish"}: app::posts: Post published post.id=42 user.id=7 tenant="acme"
//! ```
//!
//! Dependencies' lines are capped at `LOG_DEPENDENCY_LEVEL` (`info`), so a
//! `debug` level shows the application's and Kavi's lines without every
//! driver's. Name a dependency in the level to lift its cap, as in
//! `LOG_LEVEL=debug,sqlx=debug`.
//!
//! The framework logs under `kavi::` targets:
//!
//! | Target | Level | What it logs |
//! | --- | --- | --- |
//! | `kavi::request` | `info` when `APP_ENV` is `local`, `debug` otherwise | Each finished request, with `status`, `duration_ms`, and the response body `bytes` sent |
//! | `kavi::errors` | `error` | Each server error the error handler reports |
//! | `kavi::kernel` | `info` | Starting, readiness, and stopping |
//! | `kavi::server` | `info` and `debug` | The bundled server's address and failed connections |
//!
//! A request's line is written once its response's body has been sent, so
//! the duration covers the whole response. A client that leaves first is
//! logged with the status `499`. Raise a target in the level to see its
//! `debug` lines, as in `LOG_LEVEL=info,kavi::request=debug`.
//!
//! Send log lines elsewhere as well, such as to an error tracker, with
//! [`crate::foundation::Configuration::with_logging`].

mod config;
mod format;
mod install;
mod request;

pub use config::{Destination, LogChannel, LogFormat, LogLevel, Logging};
pub use install::{LogGuard, LogLayers, LoggingError};

pub(crate) use install::install;
pub(crate) use request::{RequestLine, record_route, span};

/// The target of the request's span and its summary line.
pub(crate) const REQUEST_TARGET: &str = "kavi::request";
