//! Application configuration and startup, dispatch, caller-driven serving, and shared framework errors.

mod application;
mod blueprint;
mod configure;
mod error;
mod handler;
mod host;
mod kernel;
pub mod server;
mod service;
mod stack;

pub(crate) use application::AppParts;
pub use application::Application;
pub use blueprint::Blueprint;
pub use configure::Configuration;
pub use error::{Error, ErrorContext, OrAbort};
pub use service::{ConnectionBody, ConnectionService};
pub use handler::{DefaultErrorHandler, ErrorHandler, HttpStatus, PanicError};
pub use host::{Host, Stop, Worker};
pub use stack::{MiddlewareStack, StackError};

pub(crate) use handler::Errors;
