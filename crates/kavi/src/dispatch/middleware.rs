use crate::{
    Error,
    http::{Request, Response},
    service::{Dependencies, Requirement},
};

use super::{DispatchFuture, Next};

/// Surrounds the remaining middleware and controller with before-and-after logic.
///
/// Write middleware as functions with [`macro@crate::dispatch::middleware`], which
/// implements this trait for a type named after the function. Implementing it
/// by hand is reserved for that macro.
///
/// Middleware lends its mutable request borrow to [`Next::run`] or
/// [`Next::try_run`]. After that await completes it can inspect the request
/// again and modify the owned response. Returning without invoking Next
/// short-circuits the chain; returning an [`Error`] hands it to the
/// application's [`crate::error::ErrorHandler`], which renders it for the middleware
/// further out. Code after the downstream await does not run if dispatch
/// panics or is dropped.
#[allow(async_fn_in_trait)]
pub trait Middleware: 'static {
    /// The services [`Self::handle`] resolves, in the order it resolves them.
    ///
    /// The application checks them when it is built.
    #[doc(hidden)]
    const REQUIREMENTS: &'static [Requirement] = &[];

    /// Whether only the instance closest to the route runs.
    ///
    /// When a compiled chain contains several instances of an exclusive type,
    /// the innermost one replaces the others, so a route's setting overrides
    /// its group's and the application's.
    #[doc(hidden)]
    const EXCLUSIVE: bool = false;

    /// Names the middleware in diagnostics.
    fn name(&self) -> &'static str {
        super::binding::handler_name::<Self>()
    }

    /// Borrows the request and invokes the remainder once or returns early.
    ///
    /// # Errors
    /// Returns a failure for the application's error handler.
    #[doc(hidden)]
    async fn handle(
        &self,
        request: &mut Request,
        next: Next<'_>,
        dependencies: Dependencies<'_>,
    ) -> Result<Response, Error>;
}

/// Object-compatible middleware calls borrowing the request and bound registry.
pub(crate) trait ErasedMiddleware {
    fn call<'r>(&'r self, request: &'r mut Request, next: Next<'r>) -> DispatchFuture<'r>;
}
