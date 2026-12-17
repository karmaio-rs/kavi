//! Controllers and middleware borrowing application-owned requests.
//!
//! Write both as async functions. [`macro@controller`] and [`macro@middleware`]
//! turn each into a type named after the function, so the name is what you
//! register and what identifies the handler:
//!
//! ```rust,ignore
//! #[controller]
//! async fn show(posts: &PostRepository, request: &mut Request) -> Result<Json<Post>, Error> { todo!() }
//!
//! #[middleware]
//! async fn ensure_role(auth: &Auth, request: &mut Request, next: Next<'_>, role: &Role) -> Result<Response, Error> { todo!() }
//!
//! router.get("/posts/{id}", show).middleware(ensure_role(Role::Admin));
//! ```
//!
//! Parameters are classified by position: services come before the request,
//! and a middleware's registration parameters come after `next`. Services are
//! checked against the registry when the application is built and resolved for
//! each call; parameters are borrowed from the registered middleware.
//!
//! A returned [`Error`] reaches the application's [`crate::error::ErrorHandler`],
//! which reports and renders it where it is finally rendered: [`Next::run`]
//! renders downstream failures, while [`Next::try_run`] hands them back typed.
//! [`crate::Application`] also contains panics and passes them to the same
//! handler. Calls can borrow the request, handler, and services across await
//! points without Send or Sync requirements.

mod binding;
mod chain;
mod controller;
mod group;
mod middleware;
mod next;
mod stack;

use std::{future::Future, pin::Pin};

use crate::{Error, http::Response};

pub use controller::Controller;
pub use group::{IntoMiddleware, MiddlewareGroup};
pub use kavi_macros::{controller, middleware};
pub use middleware::Middleware;
pub use next::Next;
pub use stack::{MiddlewareStack, StackError};

pub(crate) use binding::{ControllerFactory, MiddlewareFactory, defer_controller, defer_middleware};
pub(crate) use chain::Chains;
pub(crate) use controller::ErasedController;
pub(crate) use middleware::ErasedMiddleware;
pub(crate) use next::Terminal;

/// A borrowed local future used only at dispatch's dynamic storage boundary.
pub(crate) type DispatchFuture<'a> = Pin<Box<dyn Future<Output = Result<Response, Error>> + 'a>>;
