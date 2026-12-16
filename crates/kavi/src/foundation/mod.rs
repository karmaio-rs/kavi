//! Application configuration and startup, the process kernel and hosts, dispatch, and shared framework errors.

mod application;
mod background;
mod blueprint;
mod configure;
mod error;
mod handler;
mod host;
mod kernel;
mod service;
mod stack;

pub use application::Application;
pub(crate) use application::{AppParts, catch_panic};
pub(crate) use background::{Background, stopping};
pub use blueprint::Blueprint;
pub use configure::Configuration;
pub use error::{Error, ErrorContext, OrAbort};
pub use handler::{DefaultErrorHandler, ErrorHandler, HttpStatus, PanicError};
pub use host::{Host, Stop, Worker};
pub use service::{ConnectionBody, ConnectionService};
pub use stack::{MiddlewareStack, StackError};

pub(crate) use handler::Errors;
pub(crate) use handler::panics::install_hook as install_panic_hook;
