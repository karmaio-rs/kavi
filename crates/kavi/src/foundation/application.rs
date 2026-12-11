use std::{
    any::Any,
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    rc::Rc,
    task::Poll,
};

use crate::{
    Error, ErrorHandler, HttpStatus, PanicError,
    context::{self, Context, RequestInfo},
    dispatch::{
        DispatchFuture, ErasedController, ErasedMiddleware, Middleware, MiddlewareFactory, Next, Terminal,
        defer_middleware,
    },
    http::{
        Body, HeaderValue, MetadataError, Method, Request, RequestExt, RequestMetadata, Response, RoutingInfo,
        StatusCode,
        body::{HttpBody, SizeHint, TrailerHint},
        header,
    },
    routing::{BuildError, RecognitionError, Router, RoutingTable},
};

use super::Errors;

/// An assembled, worker-local application with no listener or runtime ownership.
///
/// The application owns each request and lends mutable references through the
/// middleware and controller chain. Every completed call returns an owned
/// response. Returned [`Error`] values, framework rejections, and contained
/// panics all reach one [`ErrorHandler`], which reports and renders them before
/// the response returns through middleware. Original HEAD finalization occurs
/// after all middleware returns.
/// Calls can overlap on a worker. The application never spawns tasks.
///
/// Every request runs inside its own [`Context`], installed around each poll
/// of its dispatch and of its streaming response body. [`Self::scope`] runs
/// other work, such as a test or a one-off task, inside a context of its own.
pub struct Application {
    parts: Rc<AppParts>,
    middleware: Vec<Box<dyn ErasedMiddleware>>,
    chain: Vec<usize>,
}

/// The parts of a worker's application that every context can reach.
pub(crate) struct AppParts {
    pub(crate) routes: RoutingTable,
    pub(crate) errors: Errors,
}

/// Binds routes and application middleware to the same typed dependency owner.
///
/// Initialize dependencies on their Karmaio worker and retain an application-owned
/// Rc for explicit resource shutdown after serving work settles.
#[must_use]
pub struct ApplicationBuilder<S = ()> {
    router: Router<S>,
    middleware: Vec<MiddlewareFactory<S>>,
    errors: Errors,
}

/// Representation hints retained for encoding a payload-free HEAD response.
#[derive(Clone, Copy)]
pub(super) struct HeadRepresentation {
    pub(super) size: SizeHint,
    pub(super) trailers: TrailerHint,
}

impl Application {
    /// Begins assembly around typed route declarations.
    pub fn builder<S: 'static>(router: Router<S>) -> ApplicationBuilder<S> {
        ApplicationBuilder {
            router,
            middleware: Vec::new(),
            errors: Errors::default(),
        }
    }

    /// Returns the compiled route catalog and URL generator.
    pub fn routes(&self) -> &RoutingTable {
        &self.parts.routes
    }

    /// Runs work that isn't a request inside a context of its own.
    ///
    /// The future sees a [`Context`] without request information: slots,
    /// memoized values, and the ambient helpers all work, and the context is
    /// dropped when the future completes. Use it in tests and for one-off work
    /// on a worker.
    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        let context = Context::new(Rc::clone(&self.parts), None);
        context::within(&context, future).await
    }

    /// Owns one request through dispatch and finalizes its returned response.
    ///
    /// Application middleware also surrounds metadata-validation failures. Such
    /// failures are rendered by the [`ErrorHandler`] instead of entering routing.
    /// Middleware may inspect and modify that response normally.
    ///
    /// A panic from any middleware or controller is contained here. It is
    /// reported and rendered by the [`ErrorHandler`] as a 500 with a
    /// [`PanicError`] source, so a single request cannot take the worker task
    /// down. A panic in the serving connection, before or after this call, is
    /// outside this boundary. Late response-body failures belong to the serving
    /// connection as well.
    ///
    /// The panic unwinds every frame between the defect and this boundary, so
    /// middleware that was awaiting downstream does not resume and cannot
    /// decorate the rendered response. Brand the 500 in
    /// [`ErrorHandler::render`] instead.
    ///
    /// The request's [`Context`] is installed around every poll of dispatch.
    /// When the response body streams, the context stays installed around each
    /// of its reads and lives until the body ends or is dropped.
    pub async fn handle(&self, mut request: Request) -> Response {
        request.extensions_mut().remove::<RoutingInfo>();
        let head = request.method() == Method::HEAD;
        let metadata = capture_metadata(&mut request);
        let info = RequestInfo::new(request.method().clone(), request.original_uri().clone());
        let context = Context::new(Rc::clone(&self.parts), Some(info));
        let mut response = context::within(&context, self.run(&mut request, metadata)).await;
        response.body_mut().bind_context(&context);
        if head {
            let status = response.status();
            if !status.is_informational()
                && status != StatusCode::NO_CONTENT
                && status != StatusCode::NOT_MODIFIED
                && !response.headers().contains_key(header::CONTENT_LENGTH)
                && !response.headers().contains_key(header::TRANSFER_ENCODING)
                && let Some(length) = response.body().size_hint().exact()
            {
                response
                    .headers_mut()
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
            }
            if !status.is_informational() && status != StatusCode::NO_CONTENT {
                let size = response
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .map_or_else(|| response.body().size_hint(), SizeHint::with_exact);
                let trailers = if response.headers().contains_key(header::CONTENT_LENGTH) {
                    TrailerHint::None
                } else {
                    response.body().trailer_hint()
                };
                response.extensions_mut().insert(HeadRepresentation { size, trailers });
            }
            *response.body_mut() = Body::empty();
        }
        response
    }

    /// Runs application middleware and routing, containing panics.
    async fn run(&self, request: &mut Request, metadata: Result<(), MetadataError>) -> Response {
        let errors = &self.parts.errors;
        let routing = RouteDispatch(self);
        let terminal = match metadata {
            Ok(()) => Terminal::Controller(&routing),
            Err(error) => Terminal::Error(Box::new(Error::from(error))),
        };
        let next = Next::new(&self.middleware, &self.chain, terminal, errors);
        match catch_panic(next.run(request)).await {
            Ok(response) => response,
            Err(payload) => {
                let error = Error::internal(PanicError::from_payload(&*payload));
                errors.respond(error, request)
            }
        }
    }

    async fn dispatch(&self, request: &mut Request) -> Response {
        let routes = &self.parts.routes;
        let (chain, terminal) = match routes.recognize(request.method(), request.uri()) {
            Ok(selected) => {
                if let Some(metadata) = selected.metadata {
                    request.extensions_mut().insert(metadata);
                }
                (selected.chain, Terminal::Controller(selected.controller))
            }
            Err(error) => (routes.error_chain(), Terminal::Error(Box::new(routing_error(error)))),
        };
        Next::new(routes.middleware(), chain, terminal, &self.parts.errors)
            .run(request)
            .await
    }
}

/// Catches an unwinding panic from each poll without extra bounds on the future.
///
/// Local pinning supports non-Unpin futures without allocation or unsafe projection.
/// After a panic, the future is dropped and is never polled again.
async fn catch_panic<F: Future>(future: F) -> Result<F::Output, Box<dyn Any + Send>> {
    let mut future = pin!(future);
    poll_fn(|cx| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
        Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
        Ok(Poll::Pending) => Poll::Pending,
        Err(payload) => Poll::Ready(Err(payload)),
    })
    .await
}

/// Converts a route-recognition failure into a framework error.
fn routing_error(error: RecognitionError) -> Error {
    match error {
        RecognitionError::InvalidCapture(error) => Error::with_status(StatusCode::BAD_REQUEST, error),
        RecognitionError::NotFound => Error::not_found(),
        RecognitionError::MethodNotAllowed(allowed) => Error::method_not_allowed(allowed),
    }
}

/// Enters application-owned routing through the existing terminal call contract.
struct RouteDispatch<'a>(&'a Application);

impl ErasedController for RouteDispatch<'_> {
    fn call<'a>(&'a self, request: &'a mut Request) -> DispatchFuture<'a> {
        Box::pin(async move { Ok(self.0.dispatch(request).await) })
    }
}

fn capture_metadata(request: &mut Request) -> Result<(), MetadataError> {
    if request.extensions().get::<RequestMetadata>().is_none() {
        let metadata = RequestMetadata::capture(request)?;
        request.extensions_mut().insert(metadata);
    }
    Ok(())
}

impl ApplicationBuilder<()> {
    /// Builds an application without application dependencies.
    ///
    /// # Errors
    /// Returns invalid or conflicting route declarations before exposing the application.
    pub fn build(self) -> Result<Application, BuildError> {
        self.build_with_dependencies(Rc::new(()))
    }
}

impl<S: 'static> ApplicationBuilder<S> {
    /// Appends middleware in execution order, before route selection.
    pub fn middleware(mut self, middleware: impl Middleware<S>) -> Self {
        self.middleware.push(defer_middleware(middleware));
        self
    }

    /// Replaces the handler that reports and renders failures.
    ///
    /// It receives returned [`Error`] values, framework rejections such as
    /// `404` and `405`, and caught panics. The default handler reports nothing
    /// and renders the standard JSON body.
    pub fn error_handler(mut self, handler: impl ErrorHandler + 'static) -> Self {
        self.errors.set_handler(Rc::new(handler));
        self
    }

    /// Gives failures caused by `E` the status `E` reports through [`HttpStatus`].
    ///
    /// The application searches each failure's source chain, so a wrapped `E`
    /// also matches. A status chosen explicitly when the [`Error`] was built is
    /// never replaced. Later registrations take precedence over earlier ones and
    /// over the framework's own statuses.
    pub fn error_status<E: HttpStatus>(mut self) -> Self {
        self.errors.register::<E>();
        self
    }

    /// Gives failures caused by `E` a fixed status.
    ///
    /// Use this for error types from other crates, which cannot implement
    /// [`HttpStatus`] here, such as a database driver's error that should
    /// respond with `503 Service Unavailable`. Matching and precedence follow
    /// [`Self::error_status`].
    pub fn map_error_status<E: std::error::Error + 'static>(mut self, status: StatusCode) -> Self {
        self.errors.map::<E>(status);
        self
    }

    /// Compiles routes and binds every handler to the same application dependency root.
    ///
    /// # Errors
    /// Returns invalid or conflicting route declarations. No services are initialized.
    pub fn build_with_dependencies(self, dependencies: Rc<S>) -> Result<Application, BuildError> {
        let router = self.router.build_with_dependencies(dependencies.clone())?;
        let middleware: Vec<_> = self
            .middleware
            .into_iter()
            .map(|factory| factory(dependencies.clone()))
            .collect();
        Ok(Application {
            chain: (0..middleware.len()).collect(),
            parts: Rc::new(AppParts {
                routes: router,
                errors: self.errors,
            }),
            middleware,
        })
    }
}
