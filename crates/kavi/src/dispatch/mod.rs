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
//! structure. Services come from the worker's [`crate::services::Services`]:
//! each handler declares the services it needs as
//! [`Controller::REQUIREMENTS`] or [`Middleware::REQUIREMENTS`], the
//! application checks them when it is built, and every call resolves them
//! through precomputed keys. Calls can borrow the request, handler, and
//! services across await points without Send or Sync requirements.
//!
//! Use [`macro@controller`] and [`macro@middleware`] to declare borrowed or
//! explicitly cloned services as function parameters.

mod binding;
mod controller;
mod middleware;
mod next;

use std::{future::Future, pin::Pin};

use crate::{Error, http::Response};

pub use controller::Controller;
pub use kavi_macros::{controller, middleware};
pub use middleware::Middleware;
pub use next::Next;

pub(crate) use binding::{ControllerFactory, MiddlewareFactory, defer_controller, defer_middleware};
pub(crate) use controller::ErasedController;
pub(crate) use middleware::ErasedMiddleware;
pub(crate) use next::Terminal;

/// A borrowed local future used only at dispatch's dynamic storage boundary.
pub(crate) type DispatchFuture<'a> = Pin<Box<dyn Future<Output = Result<Response, Error>> + 'a>>;
