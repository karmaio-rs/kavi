use std::{
    any::Any,
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    rc::Rc,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

use jiff::SignedDuration;
use tracing::Instrument;

use crate::{
    Error,
    context::{self, Context, RequestInfo},
    dispatch::{DispatchFuture, ErasedController, ErasedMiddleware, Next, Terminal},
    error::{ErrorConfig, PanicError},
    http::{
        Body, HeaderValue, MetadataError, Method, Request, RequestContext, RequestExt, RequestMetadata, Response,
        StatusCode, Uri,
        body::{HttpBody, SizeHint, TrailerHint},
        header,
        response::complete,
    },
    logging::RequestLine,
    routing::{RecognitionError, Recognized, RoutingTable},
    service::Services,
};

use super::{Background, Configuration};

/// An assembled, worker-local application with no listener or runtime ownership.
///
/// Configure one with [`Self::configure`]: the configuration is prepared once
/// per process into a [`super::Blueprint`], and each worker builds its own
/// application from that blueprint.
///
/// The application owns each request and lends mutable references through the
/// middleware and controller chain. Every completed call returns an owned
/// response. Returned [`Error`] values, framework rejections, and contained
/// panics all reach one [`crate::error::ErrorHandler`], which reports and renders them before
/// the response returns through middleware. Original HEAD finalization occurs
/// after all middleware returns.
/// Calls can overlap on a worker. The application spawns only the
/// background work that [`crate::task::background`] hands it.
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
    pub(crate) errors: Arc<ErrorConfig>,
    pub(crate) services: Rc<Services>,
    pub(crate) background: Background,
    /// Whether request lines are logged at `debug` rather than `info`.
    pub(crate) quiet_requests: bool,
}

/// Representation hints retained for encoding a payload-free HEAD response.
#[derive(Clone, Copy)]
pub(super) struct HeadRepresentation {
    pub(super) size: SizeHint,
    pub(super) trailers: TrailerHint,
}

impl Application {
    /// Begins configuring an application.
    ///
    /// Add providers, config sections, services, middleware, and routes, then
    /// call [`Configuration::prepare`] once per process and
    /// [`super::Blueprint::build`] on each worker.
    #[inline]
    pub fn configure() -> Configuration {
        Configuration::new()
    }

    pub(crate) fn new(parts: AppParts, middleware: Vec<Box<dyn ErasedMiddleware>>) -> Self {
        let parts = Rc::new(parts);
        parts.services.attach(&parts);
        Self {
            chain: (0..middleware.len()).collect(),
            parts,
            middleware,
        }
    }

    /// Returns the compiled route catalog and URL generator.
    pub fn routes(&self) -> &RoutingTable {
        &self.parts.routes
    }

    /// Returns this worker's services.
    #[inline]
    pub fn services(&self) -> &Services {
        &self.parts.services
    }

    /// Shuts down this worker's services that registered a shutdown, newest first.
    ///
    /// Call it after serving has stopped and in-flight work has settled, then
    /// shut the process's shared services down with
    /// [`super::Blueprint::shutdown`]. Shutdowns run inside a context of their
    /// own. Calling this again does nothing.
    pub async fn shutdown(&self) {
        self.scope(self.parts.services.shutdown()).await;
    }

    /// Stops admitting background work and waits up to `grace` for running
    /// work to finish, then cancels the rest.
    ///
    /// Work started with [`crate::task::background`] after this call fails
    /// with `503 Service Unavailable`. The process kernel calls this once
    /// serving has stopped, before [`Self::shutdown`], with what remains of
    /// `APP_SHUTDOWN_TIMEOUT`; an application embedded in another server
    /// should do the same.
    pub async fn drain_background(&self, grace: SignedDuration) {
        let grace = crate::support::duration::to_std(grace);
        let deadline = Instant::now().checked_add(grace).unwrap_or_else(far_future);
        self.parts.background.drain(deadline).await;
    }

    /// Stops admitting background work without waiting for running work.
    pub(crate) fn close_background(&self) {
        self.parts.background.close();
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
    /// failures are rendered by the [`crate::error::ErrorHandler`] instead of entering routing.
    /// Middleware may inspect and modify that response normally.
    ///
    /// A panic from any middleware or controller is contained here. It is
    /// reported and rendered by the [`crate::error::ErrorHandler`] as a 500 with a
    /// [`PanicError`] source, so a single request cannot take the worker task
    /// down. A panic in the serving connection, before or after this call, is
    /// outside this boundary. Late response-body failures belong to the serving
    /// connection as well.
    ///
    /// The panic unwinds every frame between the defect and this boundary, so
    /// middleware that was awaiting downstream does not resume and cannot
    /// decorate the rendered response. Brand the 500 in
    /// [`crate::error::ErrorHandler::render`] instead.
    ///
    /// The request's [`Context`] is installed around every poll of dispatch.
    /// When the response body streams, the context stays installed around each
    /// of its reads and lives until the body ends or is dropped.
    pub async fn handle(&self, request: Request) -> Response {
        self.respond(request, None).await
    }

    /// Handles one request, keeping its connection controls in its context.
    pub(super) async fn respond(&self, mut request: Request, connection: Option<RequestContext>) -> Response {
        let head = request.method() == Method::HEAD;
        let metadata = capture_metadata(&mut request);
        let info = RequestInfo::new(
            request.method().clone(),
            request.original_uri().clone(),
            request.origin(),
            request.ip(),
        );
        let span = crate::logging::span(
            request.method(),
            request.uri().path(),
            info.origin().and_then(Uri::scheme_str),
        );
        let context = Context::new(Rc::clone(&self.parts), Some(info));
        if !span.is_disabled() {
            context.set_span(span.clone());
        }
        // Dropped with this future when the client leaves during dispatch.
        let line = RequestLine::start(&context, self.parts.quiet_requests);
        if let Some(connection) = connection {
            context.set_connection(connection);
        }
        let mut response = context::within(&context, self.run(&mut request, metadata, &context))
            .instrument(span)
            .await;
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
            // Values the body retains, such as a file to delete once sent,
            // stay alive until the head has been transmitted.
            response.body_mut().clear();
        }
        let status = response.status().as_u16();
        response.body_mut().attach_line(line, status);
        response
    }

    /// Runs application middleware and routing, containing panics.
    async fn run(&self, request: &mut Request, metadata: Result<(), MetadataError>, context: &Context) -> Response {
        let errors = &self.parts.errors;
        let routing = RouteDispatch {
            application: self,
            context,
        };
        let terminal = match metadata {
            Ok(()) => Terminal::Controller(&routing),
            Err(error) => Terminal::Error(Box::new(Error::from(error))),
        };
        let next = Next::new(&self.middleware, &self.chain, terminal, errors);
        // A response still waiting for the request, such as a file returned
        // outside a controller or middleware, is completed here, and the
        // cookies still queued on it are sent.
        let run = async {
            let response = next.run(request).await;
            let response = complete(Ok(response), request).await;
            #[cfg(feature = "cookies")]
            let response = match response {
                Ok(mut response) => crate::http::cookie::send_remaining(&mut response)
                    .await
                    .map(|()| response),
                Err(error) => Err(error),
            };
            match response {
                Ok(response) => response,
                Err(error) => errors.respond(error, request),
            }
        };
        match catch_panic(run).await {
            Ok(response) => response,
            Err(payload) => {
                let error = Error::internal(PanicError::from_payload(&*payload));
                errors.respond(error, request)
            }
        }
    }

    /// Recognizes the request's route and runs its middleware and controller.
    ///
    /// The selected route is recorded in the request's context, where
    /// middleware and the controller read it through [`Context::route`].
    async fn dispatch(&self, request: &mut Request, context: &Context) -> Result<Response, Error> {
        let routes = &self.parts.routes;
        let host = request.authority().map(|authority| authority.host());
        let (chain, terminal) = match routes.recognize(request.method(), host, request.uri()) {
            Ok(Recognized::Route {
                controller,
                chain,
                matched,
            }) => {
                context.set_route(matched);
                (chain, Terminal::Controller(controller))
            }
            Ok(Recognized::Fallback {
                controller,
                chain,
                matched,
            }) => {
                context.set_route(matched);
                (chain, Terminal::Controller(controller))
            }
            Ok(Recognized::Options(allowed)) => (
                routes.error_chain(),
                Terminal::Response(Box::new(options_response(&allowed))),
            ),
            Err(error) => (routes.error_chain(), Terminal::Error(Box::new(routing_error(error)))),
        };
        Next::new(routes.middleware(), chain, terminal, &self.parts.errors)
            .try_run(request)
            .await
    }
}

/// Catches an unwinding panic from each poll without extra bounds on the future.
///
/// Local pinning supports non-Unpin futures without allocation or unsafe projection.
/// After a panic, the future is dropped and is never polled again.
pub(crate) async fn catch_panic<F: Future>(future: F) -> Result<F::Output, Box<dyn Any + Send>> {
    let mut future = pin!(future);
    poll_fn(|cx| {
        match catch_unwind(AssertUnwindSafe(|| {
            let _catching = crate::error::handler::panics::Catching::enter();
            future.as_mut().poll(cx)
        })) {
            Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
            Ok(Poll::Pending) => Poll::Pending,
            Err(payload) => Poll::Ready(Err(payload)),
        }
    })
    .await
}

/// An instant far enough ahead to stand in for an unrepresentable deadline.
fn far_future() -> Instant {
    Instant::now() + Duration::from_secs(60 * 60 * 24 * 365)
}

/// Converts a route-recognition failure into a framework error.
fn routing_error(error: RecognitionError) -> Error {
    match error {
        RecognitionError::InvalidCapture(error) => Error::with_status(StatusCode::BAD_REQUEST, error),
        RecognitionError::NotFound => Error::not_found(),
        RecognitionError::MethodNotAllowed(allowed) => Error::method_not_allowed(allowed),
    }
}

/// Answers an `OPTIONS` request for a path whose routes don't handle `OPTIONS`.
///
/// The response lists the methods the path supports and has no content.
fn options_response(allowed: &[Method]) -> Response {
    let mut list = String::new();
    for method in allowed {
        if !list.is_empty() {
            list.push_str(", ");
        }
        list.push_str(method.as_str());
    }
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    let allow = HeaderValue::try_from(list).expect("method names are valid header values");
    response.headers_mut().insert(header::ALLOW, allow);
    response
}

/// Enters application-owned routing through the existing terminal call contract.
struct RouteDispatch<'a> {
    application: &'a Application,
    context: &'a Context,
}

impl ErasedController for RouteDispatch<'_> {
    fn call<'a>(&'a self, request: &'a mut Request) -> DispatchFuture<'a> {
        Box::pin(self.application.dispatch(request, self.context))
    }
}

fn capture_metadata(request: &mut Request) -> Result<(), MetadataError> {
    if request.extensions().get::<RequestMetadata>().is_none() {
        let metadata = RequestMetadata::capture(request)?;
        request.extensions_mut().insert(metadata);
    }
    Ok(())
}
