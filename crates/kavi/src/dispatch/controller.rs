use std::ops::AsyncFn;

use crate::{
    Error,
    http::{IntoResponse, Request, Response},
};

use super::DispatchFuture;

/// Handles a borrowed request using application dependencies of type `S`.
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
/// The [`crate::controller`] macro binds borrowed dependency parameters through
/// [`super::Provide`]. Call the generated factory when registering a controller.
/// Dependencies remain outside the request and can be borrowed across await
/// points. `#[dependency(clone)]` explicitly acquires an owned dependency handle.
///
/// Async functions and reusable async closures accepting `&mut Request` and
/// returning an [`IntoResponse`] implement this trait automatically, ignoring
/// `S`. Controllers own their captures or borrow them for `'static`; call
/// futures may borrow the controller, request, and services. Neither needs to
/// be Send or Sync.
#[allow(async_fn_in_trait)]
pub trait Controller<S = ()>: 'static {
    /// Handles the request and returns a complete response or a failure to render.
    ///
    /// # Errors
    /// Returns a failure for the application's error handler.
    async fn handle(&self, request: &mut Request, dependencies: &S) -> Result<Response, Error>;
}

impl<F, S, R> Controller<S> for F
where
    F: for<'r> AsyncFn(&'r mut Request) -> R + 'static,
    R: IntoResponse + 'static,
{
    #[inline]
    async fn handle(&self, request: &mut Request, _: &S) -> Result<Response, Error> {
        self(request).await.into_outcome()
    }
}

/// Object-compatible calls whose futures borrow the request and bound owner.
pub(crate) trait ErasedController {
    fn call<'r>(&'r self, request: &'r mut Request) -> DispatchFuture<'r>;
}
