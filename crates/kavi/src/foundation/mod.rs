//! Application dispatch, caller-driven serving, and shared framework errors.

mod application;
mod error;
mod handler;
pub mod server;

pub(crate) use application::AppParts;
pub use application::{Application, ApplicationBuilder};
pub use error::{Error, ErrorContext, OrAbort};
pub use handler::{DefaultErrorHandler, ErrorHandler, HttpStatus, PanicError};

pub(crate) use handler::Errors;
