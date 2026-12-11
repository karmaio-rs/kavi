//! Controllers and middleware borrowing application-owned requests.
//!
//! A Controller handles `&mut Request` and returns a response or a framework
//! [`Error`]. Handler adapters accept any response-convertible value, including
//! `Result<T, E>` when both branches implement [`crate::http::IntoResponse`].
//! A returned [`Error`] reaches the application's [`crate::ErrorHandler`], which
//! reports and renders it before the response returns to middleware.
//!
//! Middleware can modify the request before lending it to [`Next::run`], then
//! inspect the request and concrete response afterward. Early responses and
//! returned errors skip the remaining chain. [`crate::Application`] also contains
//! panics and passes them to the same error handler.
//!
//! Request data remains on the request; Next stores only the remaining call
//! structure. Typed application dependencies are bound separately through Provide.
//! Calls can borrow the request, handler, and services across await points without
//! Send or Sync requirements.
//!
//! Use [`macro@controller`] and [`macro@middleware`] to declare borrowed or
//! explicitly cloned application dependencies as function parameters. Router
//! compilation binds all handlers to one shared dependency owner.

mod binding;
mod controller;
mod dependencies;
mod middleware;
mod next;

use std::{future::Future, pin::Pin};

use crate::{Error, http::Response};

pub use controller::Controller;
pub use dependencies::Provide;
pub use kavi_macros::{controller, middleware};
pub use middleware::Middleware;
pub use next::Next;

pub(crate) use binding::{ControllerFactory, MiddlewareFactory, defer_controller, defer_middleware};
pub(crate) use controller::ErasedController;
pub(crate) use middleware::ErasedMiddleware;
pub(crate) use next::Terminal;

/// A borrowed local future used only at dispatch's dynamic storage boundary.
pub(crate) type DispatchFuture<'a> = Pin<Box<dyn Future<Output = Result<Response, Error>> + 'a>>;
