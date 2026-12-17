//! Reporting and rendering the failures that reach the application.
//!
//! [`crate::Error`] is the framework's error type. This module holds the
//! policy around it: the [`ErrorHandler`] that reports and renders failures,
//! the statuses registered through [`ErrorConfig`], the [`HttpStatus`] trait
//! and derive for application error types, and [`log()`], the default report.

pub(crate) mod failure;
pub(crate) mod handler;

pub use handler::{DefaultErrorHandler, ErrorConfig, ErrorHandler, HttpStatus, PanicError};
pub use kavi_macros::HttpStatus;

use crate::Error;

pub(crate) use handler::panics::install_hook as install_panic_hook;

/// The target of the line [`log`] writes.
pub(crate) const TARGET: &str = "kavi::error";

/// Writes a failure to the log at the `error` level.
///
/// The line's message is the failure's own, with its context first. Its
/// fields record the source's `type`, the `location` where the failure was
/// created (or, for a panic, where the panic occurred), and its `causes` below
/// the source, when it has any. The default
/// [`ErrorHandler::report`] calls it for every server error; a handler
/// replacing `report` calls it to keep the line:
///
/// ```rust
/// use kavi::{Error, error::ErrorHandler};
///
/// struct Alerting;
///
/// impl ErrorHandler for Alerting {
///     fn report(&self, error: &Error) {
///         kavi::error::log(error);
///         // ...then alert the team.
///     }
/// }
/// ```
pub fn log(error: &Error) {
    let panic = error.downcast_ref::<PanicError>();
    let location = match panic {
        Some(panic) => panic.location().map(str::to_owned),
        None => error.location().map(ToString::to_string),
    };
    let causes: Vec<String> = error.chain().skip(1).map(ToString::to_string).collect();
    let causes = (!causes.is_empty()).then(|| serde_json::to_string(&causes).unwrap_or_default());
    let kind = error.source_type().unwrap_or("kavi::Error");
    match (panic, &location) {
        (Some(panic), Some(location)) => tracing::error!(
            target: TARGET,
            r#type = kind,
            location = location.as_str(),
            causes = causes.as_deref(),
            "panic at {location}: {}",
            panic.message()
        ),
        (Some(panic), None) => tracing::error!(
            target: TARGET,
            r#type = kind,
            causes = causes.as_deref(),
            "panic: {}",
            panic.message()
        ),
        (None, _) => tracing::error!(
            target: TARGET,
            r#type = kind,
            location = location.as_deref(),
            causes = causes.as_deref(),
            "{error}"
        ),
    }
}
