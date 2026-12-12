use crate::{
    Error,
    http::{IntoResponse, Request, Response},
    routing::{ParamsKind, Untyped},
    services::{Dependencies, Requirement},
};

use super::DispatchFuture;

/// Handles a borrowed request, resolving the services it declares.
///
/// Write controllers as functions with [`macro@crate::controller`], which
/// implements this trait for a unit struct named after the function. That name
/// is what you register and what identifies the route:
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
///
/// let mut router = kavi::routing::Router::new();
/// router.get("/posts/{id}", show);
/// ```
///
/// The application owns the request throughout dispatch. A controller may read
/// or modify its head and consume its body through [`crate::http::RequestExt`],
/// and returns an owned response, or an [`Error`] that the application's
/// [`crate::ErrorHandler`] reports and renders before it returns through
/// middleware. Calls can borrow the controller, request, and services across
/// await points without Send or Sync requirements.
///
/// Async closures accepting `&mut Request` and returning an [`IntoResponse`]
/// also implement this trait, for quick routes that need no services. They
/// have no name to link to.
#[allow(async_fn_in_trait)]
pub trait Controller: 'static {
    /// The services [`Self::handle`] resolves, in the order it resolves them.
    ///
    /// The application checks them when it is built, so a missing service is
    /// reported with the route's source location before anything is served.
    #[doc(hidden)]
    const REQUIREMENTS: &'static [Requirement] = &[];

    /// How links to the controller's route fill its parameters:
    /// [`crate::routing::Untyped`], or [`crate::routing::Typed`] for
    /// `#[controller(params = T)]`.
    type Params: ParamsKind;

    /// Names the controller in diagnostics.
    fn name(&self) -> &'static str {
        super::binding::handler_name::<Self>()
    }

    /// Handles the request and returns a complete response or a failure to render.
    ///
    /// # Errors
    /// Returns a failure for the application's error handler.
    #[doc(hidden)]
    async fn handle(&self, request: &mut Request, dependencies: Dependencies<'_>) -> Result<Response, Error>;
}

impl<F, R> Controller for F
where
    F: for<'r> AsyncFn(&'r mut Request) -> R + 'static,
    R: IntoResponse + 'static,
{
    type Params = Untyped;

    #[inline]
    async fn handle(&self, request: &mut Request, _: Dependencies<'_>) -> Result<Response, Error> {
        self(request).await.into_outcome()
    }
}

/// Object-compatible calls whose futures borrow the request and bound registry.
pub(crate) trait ErasedController {
    fn call<'r>(&'r self, request: &'r mut Request) -> DispatchFuture<'r>;
}
