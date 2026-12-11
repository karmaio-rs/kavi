//! Core building blocks for the Kavi web framework on Karmaio.
//!
//! HTTP messages, extractors, and response types live in [`http`].
//! [`routing`] selects paths and methods; [`Application`] executes [`dispatch`] controllers and middleware.
//! [`foundation::server`] adapts accepted transports to the application.
//! [`Error`] provides the shared framework error contract.
//!
//! A controller returns a response-convertible value, including `Result<T, E>`
//! when both branches implement [`http::IntoResponse`]. A returned [`Error`]
//! reaches the application's [`ErrorHandler`], which reports server errors and
//! renders every failure before the response returns through middleware. Any
//! standard error converts into [`Error`], so `?` propagates foreign failures:
//!
//! ```rust
//! use kavi::{Error, ErrorContext, controller};
//! use kavi::http::{Request, RequestExt};
//!
//! #[controller]
//! async fn show(request: &mut Request) -> Result<String, Error> {
//!     let id = request.param::<u64>("id")?;
//!     let motd = std::fs::read_to_string("motd.txt").context("the message of the day can't be read")?;
//!     Ok(format!("user {id}: {motd}"))
//! }
//! ```
//!
//! Framework failures carry their own status. Give an application error type a
//! status with `#[derive(HttpStatus)]` and [`foundation::Configuration::error_status`], or map a
//! foreign type with [`foundation::Configuration::map_error_status`]; other sources
//! respond with a 500. [`Application`] also contains panics and passes them to
//! the same [`ErrorHandler`], which renders a generic 500 so the caller never
//! sees the panic's message. Replace the handler with
//! [`foundation::Configuration::error_handler`].

#![forbid(unsafe_code)]

pub mod config;
pub mod context;
pub mod dispatch;
pub mod foundation;
pub mod http;
pub mod routing;
pub mod services;
pub mod support;
pub mod task;

pub use context::report;
pub use foundation::Error;
pub use foundation::{
    Application, Blueprint, DefaultErrorHandler, ErrorContext, ErrorHandler, HttpStatus, OrAbort, PanicError,
};
pub use kavi_macros::{HttpStatus, Provider, controller, middleware, scoped, shared, singleton};
pub use services::{Provider, service};
