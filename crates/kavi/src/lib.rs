//! Core building blocks for the Kavi web framework on Karmaio.
//!
//! HTTP messages, extractors, and response types live in [`http`].
//! [`routing`] selects paths and methods; [`Application`] executes [`dispatch`] controllers and middleware.
//! [`Application::http_service`] takes requests from any Vakya connection driver.
//! [`Error`] provides the shared framework error contract.
//!
//! An application is configured with [`Application::configure`] in the
//! application's `src/app.rs`, and its `main` calls
//! [`foundation::Configuration::run`], which owns the process: it reads the
//! environment and `.env`, prepares the application once per process into a
//! [`Blueprint`], builds it on every worker thread, and runs the registered
//! [`foundation::Host`]s until a stop signal. Kavi itself binds no sockets: a
//! host, such as the optional bundled HTTP/1 server, accepts connections and
//! feeds them to [`Application::http_service`], which any Vakya connection
//! driver accepts. Packages plug in
//! through [`Provider`]s. [`config`](mod@config) loads typed sections from the
//! environment, and [`services`] holds each worker's registry: controllers,
//! middleware, and factories declare the services they need as parameters, and
//! the application checks every declaration before it serves anything.
//!
//! Every request, boot hook, and [`Application::scope`] runs inside a
//! [`context::Context`]. Code anywhere below it reaches the context and the
//! ambient helpers without new parameters: [`context::current`],
//! [`config()`], [`service`], [`url::route`], and [`report`]. Each returns a
//! `Result` outside a unit of work instead of panicking.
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
#[cfg(feature = "crypt")]
pub mod crypt;
pub mod dispatch;
pub mod errors;
pub mod foundation;
#[cfg(feature = "views")]
pub mod head;
pub mod http;
pub mod logging;
pub mod prelude;
pub mod routing;
pub mod services;
#[cfg(feature = "session")]
pub mod session;
pub mod support;
pub mod task;
pub mod url;
pub mod validation;
#[cfg(feature = "views")]
pub mod view;

pub use config::paths;
pub use config::section as config;
pub use context::report;
pub use foundation::Error;
pub use foundation::{
    Application, Blueprint, DefaultErrorHandler, ErrorContext, ErrorHandler, HttpStatus, OrAbort, PanicError,
};
pub use kavi_macros::{HttpStatus, Provider, controller, embed, middleware, scoped, shared, singleton};
pub use services::{Provider, service};

/// Items generated code refers to. Not public API.
#[doc(hidden)]
pub mod __private {
    pub use regex;
    pub use serde;
}
