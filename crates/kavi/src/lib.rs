//! Core building blocks for the Kavi web framework on Karmaio.
//!
//! HTTP messages, request readers, and response types live in [`http`].
//! [`routing`] selects paths and methods; [`Application`] executes [`dispatch`] controllers and middleware.
//! [`Application::http_service`] takes requests from any Vakya connection driver.
//! [`Error`] provides the shared framework error contract.
//!
//! An application is configured with [`Application::configure`] in the
//! application's `src/app.rs`, and its `main` calls
//! [`foundation::Configuration::run`], which owns the process: it reads the
//! environment and `.env`, prepares the application once per process into a
//! [`foundation::Blueprint`], builds it on every worker thread, and runs the registered
//! [`foundation::Host`]s until a stop signal. Kavi itself binds no sockets: a
//! host, such as the optional bundled HTTP/1 server, accepts connections and
//! feeds them to [`Application::http_service`], which any Vakya connection
//! driver accepts. Packages plug in
//! through [`service::Provider`]s. [`config`](mod@config) loads typed sections from the
//! environment, and [`service`](mod@service) holds each worker's registry: controllers,
//! middleware, and factories declare the services they need as parameters, and
//! the application checks every declaration before it serves anything.
//!
//! Every request, boot hook, and [`Application::scope`] runs inside a
//! [`context::Context`]. Code anywhere below it reaches the context and the
//! ambient helpers without new parameters: [`context::current`],
//! [`config()`], [`service()`], [`routing::url::route`], and [`report`]. Each returns a
//! `Result` outside a unit of work instead of panicking.
//!
//! A controller returns a response-convertible value, including `Result<T, E>`
//! when both branches implement [`http::IntoResponse`]. A returned [`Error`]
//! reaches the application's [`error::ErrorHandler`], which reports server errors and
//! renders every failure before the response returns through middleware. Any
//! standard error converts into [`Error`], so `?` propagates foreign failures:
//!
//! ```rust
//! use kavi::{Error, ErrorContext, dispatch::controller};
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
//! status with `#[derive(HttpStatus)]` and [`error::ErrorConfig::status`], or map a
//! foreign type with [`error::ErrorConfig::map`]; other sources
//! respond with a 500. [`Application`] also contains panics and passes them to
//! the same handler, which renders a generic 500 so the caller never
//! sees the panic's message. Replace the handler with
//! [`error::ErrorConfig::handler`] in
//! [`foundation::Configuration::with_errors`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod context;
#[cfg(feature = "crypt")]
pub mod crypt;
pub mod dispatch;
pub mod error;
pub mod foundation;
pub mod http;
pub mod logging;
pub mod prelude;
pub mod routing;
pub mod service;
pub mod support;
pub mod task;
pub mod validation;
#[cfg(feature = "views")]
pub mod view;

pub use error::failure::{Error, ErrorContext, OrAbort};
pub use foundation::Application;
pub use kavi_macros::embed;

/// Returns the loaded section `T` through the current unit of work.
///
/// Prefer injecting `&T` into a
/// controller or factory, which is checked when the application is built; use
/// this where a parameter can't reach, such as in a model method or a helper.
///
/// ```rust
/// # use kavi::{Error, config::Section};
/// #[derive(Section)]
/// struct MailConfig {
///     #[env("MAIL_FROM")]
///     from: String,
/// }
///
/// fn sender() -> Result<String, Error> {
///     Ok(kavi::config::<MailConfig>()?.from.clone())
/// }
/// ```
///
/// It returns the section the worker's services hold, so it always agrees
/// with an injected `&T`: when a test swaps the section, this returns the
/// replacement. [`config::Config`], which configuration hooks receive, keeps
/// the section as loaded.
///
/// # Errors
/// Returns an error outside every unit of work, or when section `T` wasn't
/// declared.
pub fn config<T: Send + Sync + 'static>() -> std::result::Result<service::ServiceRef<T>, Error> {
    let context = context::current()?;
    let services = &context.app().services;
    if services.contains::<T>() {
        services.built::<T>()
    } else {
        services.config().section_ref::<T>()
    }
}

/// Resolves a registered service through the current unit of work.
///
/// This is the unchecked escape hatch: a controller or factory that declares
/// `&T` as a parameter is checked when the application is built, but this
/// lookup is only checked when it runs. Use it where a parameter can't reach,
/// such as inside an extractor or a model method. Scoped services resolve to
/// the current unit of work's instance. Inside a worker service's factory, the
/// lookup is checked as the factory's own, so a scoped service or a cycle is
/// an error.
///
/// A scoped service whose factory takes `&Request` can only be built by a
/// controller or middleware that declares it, because only they hold the
/// request. Once built, this returns it for the rest of the unit of work.
///
/// ```rust
/// # use kavi::Error;
/// # struct Mailer;
/// # impl Mailer { async fn send(&self) {} }
/// async fn welcome() -> Result<(), Error> {
///     let mailer = kavi::service::<Mailer>().await?;
///     mailer.send().await;
///     Ok(())
/// }
/// ```
///
/// # Errors
/// Returns an error outside every unit of work, when nothing registers `T`,
/// when building `T` fails, or when the lookup is refused as described above.
pub async fn service<T: ?Sized + 'static>() -> std::result::Result<service::ServiceRef<T>, Error> {
    let context = context::current()?;
    context.app().services.owned::<T>().await
}

/// Reports a failure that was handled, and carries on.
///
/// The failure goes through the application's [`crate::error::ErrorHandler`] exactly
/// as a returned failure would: registered statuses are applied, then
/// [`crate::error::ErrorHandler::should_report`] decides whether
/// [`crate::error::ErrorHandler::report`] sees it. Nothing is rendered. Outside every
/// unit of work there is no handler to report to, and the failure is dropped.
///
/// ```rust
/// # use kavi::{Error, dispatch::controller};
/// # use kavi::http::Request;
/// # async fn send_receipt() -> Result<(), std::io::Error> { Ok(()) }
/// #[controller]
/// async fn checkout(request: &mut Request) -> Result<&'static str, Error> {
///     if let Err(error) = send_receipt().await {
///         kavi::report(error);
///     }
///     Ok("Thank you for your order")
/// }
/// ```
#[track_caller]
pub fn report(error: impl Into<Error>) {
    let error = error.into();
    if let Some(context) = context::installed() {
        context.app().errors.report(error);
    }
}

/// A result whose error defaults to Kavi's [`Error`].
///
/// ```rust
/// use kavi::http::{Request, RequestExt};
///
/// #[kavi::dispatch::controller]
/// async fn show(request: &mut Request) -> kavi::Result<String> {
///     let id = request.param::<u64>("id")?;
///     Ok(format!("user {id}"))
/// }
/// ```
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Items generated code refers to. Not public API.
#[doc(hidden)]
pub mod __private {
    pub use regex;
    pub use serde;

    /// Support for `#[derive(Section)]`.
    pub mod config {
        pub use crate::config::generated::*;
    }

    /// Support for `#[derive(Cookie)]`.
    #[cfg(feature = "cookies")]
    pub mod cookie {
        pub use crate::http::cookie::generated::*;
    }

    /// Support for `#[derive(Input)]`.
    pub mod decode {
        pub use crate::http::input::decode::generated::*;
    }

    /// Support for `resource!`.
    pub mod routing {
        pub use crate::routing::resource::{__AddAction, __Missing, __Probe, __SkipAction};
    }

    /// Support for the service attributes.
    pub mod service {
        pub use crate::service::generated::*;
    }

    /// Support for `#[derive(View)]` and `view::data!`.
    #[cfg(feature = "views")]
    pub mod view {
        pub use crate::view::generated::*;
    }
}
