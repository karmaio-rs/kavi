use std::ops::AsyncFn;

use crate::{
    Error,
    http::{IntoResponse, Request, Response},
    services::{Dependencies, Requirement},
};

use super::DispatchFuture;

/// Handles a borrowed request, resolving the services it declares.
///
/// The application retains ownership of the request throughout dispatch. A
/// controller may read or modify its head and consume its body through
/// [`crate::http::RequestExt`]. It returns an owned response whose body may
/// outlive dispatch; that body cannot borrow the request. Alternatively, it
/// returns an [`Error`], which the application's [`crate::ErrorHandler`]
/// reports and renders before the response returns through middleware.
///
/// A handler may return any [`IntoResponse`] value, including `Result<T, E>`
/// when both branches implement that trait. The adapter separates the selected
/// branch with [`IntoResponse::into_outcome`], so `?` on any standard error
/// reaches the error handler.
///
/// ```rust
/// use kavi::{Error, controller};
/// use kavi::http::{Request, RequestExt, response::JsonResponse};
///
/// #[controller]
/// async fn show(request: &mut Request) -> Result<JsonResponse<u64>, Error> {
///     let id = request.param::<u64>("id")?;
///     Ok(JsonResponse(id))
/// }
/// ```
///
/// The [`crate::controller`] macro turns the function's service parameters
/// into [`Self::REQUIREMENTS`], which the application checks against the
/// registered services before it serves anything. Each call then resolves them
/// from the worker's registry and lends them to the function across await
/// points. `#[dependency(clone)]` acquires an owned handle instead.
///
/// Async functions and reusable async closures accepting `&mut Request` and
/// returning an [`IntoResponse`] implement this trait automatically and need
/// no services. Controllers own their captures or borrow them for `'static`;
/// call futures may borrow the controller, request, and services. Neither
/// needs to be Send or Sync.
#[allow(async_fn_in_trait)]
pub trait Controller: 'static {
    /// The services [`Self::handle`] resolves, in the order it resolves them.
    ///
    /// The application checks them when it is built, so a missing service is
    /// reported with the route's source location before anything is served.
    const REQUIREMENTS: &'static [Requirement] = &[];

    /// Names the controller in diagnostics.
    fn name(&self) -> &'static str {
        super::binding::handler_name::<Self>()
    }

    /// Handles the request and returns a complete response or a failure to render.
    ///
    /// Resolve the services listed in [`Self::REQUIREMENTS`] through
    /// [`Dependencies::injector`], by their position in that list.
    ///
    /// # Errors
    /// Returns a failure for the application's error handler.
    async fn handle(&self, request: &mut Request, dependencies: Dependencies<'_>) -> Result<Response, Error>;
}

impl<F, R> Controller for F
where
    F: for<'r> AsyncFn(&'r mut Request) -> R + 'static,
    R: IntoResponse + 'static,
{
    #[inline]
    async fn handle(&self, request: &mut Request, _: Dependencies<'_>) -> Result<Response, Error> {
        self(request).await.into_outcome()
    }
}

/// Object-compatible calls whose futures borrow the request and bound registry.
pub(crate) trait ErasedController {
    fn call<'r>(&'r self, request: &'r mut Request) -> DispatchFuture<'r>;
}
