use std::ops::AsyncFn;

use crate::{
    Error,
    http::{IntoResponse, Request, Response},
    services::{Dependencies, Requirement},
};

use super::{DispatchFuture, Next};

/// Surrounds the remaining middleware and controller with before-and-after logic.
///
/// Middleware temporarily lends its mutable request borrow to [`Next::run`].
/// After that await completes it can inspect the request again and modify the
/// owned response. Returning without invoking Next short-circuits the chain.
/// The continuation is consumed at most once and contains no request data.
///
/// Downstream handler results are converted before returning through
/// [`Next::run`], so middleware receives a concrete response for both success
/// and failure; a downstream [`Error`] has already been reported and rendered by
/// the application's [`crate::ErrorHandler`]. A middleware may itself return an
/// [`Error`] to short-circuit, and outer middleware receive its rendered response.
///
/// The [`macro@crate::middleware`] macro turns the function's service
/// parameters into [`Self::REQUIREMENTS`], checked when the application is
/// built, and resolves them for each call. Borrowed services can be used across
/// await points; `#[dependency(clone)]` explicitly acquires an owned handle.
/// Register the generated middleware with the router or the application's
/// middleware stack.
///
/// Every completed call returns a response or an [`Error`]; `?` works on any
/// standard error. Outer middleware receives rendered responses for routing
/// misses and framework checks as well. Returning a response does not mean its streaming body was transmitted.
/// Code after the downstream await does not run if dispatch panics or is dropped.
///
/// Async functions and reusable async closures accepting `&mut Request` and Next
/// that return an [`IntoResponse`] implement this trait automatically. Instances
/// own their captures or borrow them for `'static`; call futures may borrow the
/// request and services. Neither instances nor their futures need to be
/// Send or Sync.
#[allow(async_fn_in_trait)]
pub trait Middleware: 'static {
    /// The services [`Self::handle`] resolves, in the order it resolves them.
    ///
    /// The application checks them when it is built.
    const REQUIREMENTS: &'static [Requirement] = &[];

    /// Names the middleware in diagnostics.
    fn name(&self) -> &'static str {
        super::binding::handler_name::<Self>()
    }

    /// Borrows the request and invokes the remainder once or returns an early response.
    ///
    /// Resolve the services listed in [`Self::REQUIREMENTS`] through
    /// [`Dependencies::injector`], by their position in that list.
    ///
    /// # Errors
    /// Returns a failure for the application's error handler.
    async fn handle(
        &self,
        request: &mut Request,
        next: Next<'_>,
        dependencies: Dependencies<'_>,
    ) -> Result<Response, Error>;
}

impl<F, R> Middleware for F
where
    F: for<'r, 'n> AsyncFn(&'r mut Request, Next<'n>) -> R + 'static,
    R: IntoResponse + 'static,
{
    #[inline]
    async fn handle(&self, request: &mut Request, next: Next<'_>, _: Dependencies<'_>) -> Result<Response, Error> {
        self(request, next).await.into_outcome()
    }
}

/// Object-compatible middleware calls borrowing the request and bound registry.
pub(crate) trait ErasedMiddleware {
    fn call<'r>(&'r self, request: &'r mut Request, next: Next<'r>) -> DispatchFuture<'r>;
}
