use std::{any::Any, error::Error as StdError, fmt, sync::Arc};

use http::StatusCode;

use crate::http::{Request, Response};

use crate::Error;

/// Reports and renders every failure that reaches the application boundary.
///
/// A controller or middleware returning `Err(Error)` reaches this handler, as do
/// routing failures (`404`, `405`), rejected request metadata, and caught panics.
/// The application first applies the statuses registered with
/// [`ErrorConfig::status`](crate::error::ErrorConfig::status) and
/// [`ErrorConfig::map`](crate::error::ErrorConfig::map), then asks
/// [`Self::should_report`], reports the failure when it agrees, and renders it.
/// Middleware outside the failing handler receive the rendered response, so they
/// can decorate it like any other.
///
/// A handler result whose error type renders itself through
/// [`crate::http::IntoResponse`] keeps that rendering and does not reach this
/// handler, unless the type overrides
/// [`crate::http::IntoResponse::into_outcome`].
///
/// A panic unwinds every frame between the defect and the application boundary,
/// so middleware awaiting downstream does not resume and cannot decorate the
/// 500. The rendered response must not describe the panic; [`PanicError`]
/// carries its message for reports only.
///
/// Reports run inside the failing unit of work's [`crate::context::Context`],
/// so a report can describe the request, or the job or boot hook, through
/// [`crate::context::current`]. [`crate::report`] sends failures that were
/// handled to the same report.
///
/// ```rust
/// use kavi::{Error, context, error::{ErrorHandler, PanicError}};
///
/// struct Logged;
///
/// impl ErrorHandler for Logged {
///     fn report(&self, error: &Error) {
///         let target = context::current()
///             .ok()
///             .and_then(|cx| cx.request().map(|request| format!("{} {}", request.method(), request.uri())))
///             .unwrap_or_default();
///         match error.downcast_ref::<PanicError>() {
///             Some(panic) => eprintln!("{target}: panic: {}", panic.message()),
///             None => eprintln!("{target}: {error}"),
///         }
///     }
/// }
/// ```
pub trait ErrorHandler {
    /// Decides whether a failure is reported.
    ///
    /// The default reports server errors (`5xx`) and treats every other status
    /// as an expected outcome, such as a missing record or invalid input.
    fn should_report(&self, error: &Error) -> bool {
        error.status_code().is_server_error()
    }

    /// Observes a failure that [`Self::should_report`] accepted.
    ///
    /// It runs inside the failing unit of work's context; read the request
    /// or other details through [`crate::context::current`]. The default
    /// implementation logs the failure at the `error` level with
    /// [`crate::error::log`]; a handler replacing it calls `log` to keep the
    /// log line.
    fn report(&self, error: &Error) {
        crate::error::log(error);
    }

    /// Renders a failure into the response sent through the remaining middleware.
    ///
    /// The default redirects a browser back to a form that failed
    /// validation, through [`crate::validation::respond`], and renders
    /// [`Error::into_response`]'s JSON body otherwise. A handler replacing it
    /// calls `respond` to keep the redirect.
    fn render(&self, error: Error, request: &Request) -> Response {
        crate::validation::respond(&error, request).unwrap_or_else(|| error.into_response())
    }
}

/// The standard error handler.
///
/// It logs server errors (`5xx`), redirects a browser back to a form that
/// failed validation, and renders the standard JSON body otherwise.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultErrorHandler;

impl ErrorHandler for DefaultErrorHandler {}

/// Gives an application error type its HTTP status.
///
/// Register the type with [`ErrorConfig::status`](crate::error::ErrorConfig::status). Any
/// failure whose source chain contains this type then responds with the
/// returned status, unless the failure's status was chosen explicitly.
/// Unregistered types respond with `500 Internal Server Error`.
///
/// Derive it with `#[status(..)]` on a struct, or on each variant of an enum.
/// An enum's own `#[status(..)]` applies to variants without one:
///
/// ```rust
/// use kavi::error::HttpStatus;
/// use kavi::http::StatusCode;
///
/// #[derive(Debug, thiserror::Error, HttpStatus)]
/// #[error("This time slot is already booked")]
/// #[status(409)]
/// struct BookingConflict;
///
/// #[derive(Debug, thiserror::Error, HttpStatus)]
/// #[status(500)]
/// enum PaymentError {
///     #[error("The card was declined")]
///     #[status(StatusCode::PAYMENT_REQUIRED)]
///     Declined,
///     #[error("The amount {0} is below the minimum")]
///     #[status(422)]
///     BelowMinimum(u64),
///     #[error("The receipt couldn't be saved")]
///     Receipt(#[from] std::io::Error),
/// }
///
/// assert_eq!(BookingConflict.status(), StatusCode::CONFLICT);
/// assert_eq!(PaymentError::BelowMinimum(1).status(), StatusCode::UNPROCESSABLE_ENTITY);
/// ```
///
/// Implement it by hand when the status depends on the error's data.
pub trait HttpStatus: StdError + 'static {
    /// Returns the status this failure responds with.
    fn status(&self) -> StatusCode;
}

/// The panic that escaped a controller or middleware.
///
/// It is the source of the [`Error`] passed to [`ErrorHandler::report`], so a
/// report can log what the panic said without the caller ever seeing it. The
/// default rendering never exposes it, because a server error renders the
/// status reason instead.
#[derive(Debug)]
pub struct PanicError {
    message: String,
    location: Option<String>,
}

impl PanicError {
    /// Captures the message from a panic payload.
    ///
    /// A panic carries either a `&str`, a `String`, or an arbitrary value. The
    /// last case has no message, and a report records that instead.
    pub fn from_payload(payload: &(dyn Any + Send)) -> Self {
        let message = if let Some(message) = payload.downcast_ref::<&str>() {
            (*message).to_owned()
        } else if let Some(message) = payload.downcast_ref::<String>() {
            message.clone()
        } else {
            String::from("a panic occurred without a message")
        };
        Self {
            message,
            location: panics::take_location(),
        }
    }

    /// Returns the message the panic carried.
    #[inline]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the file, line, and column where the panic occurred, such as
    /// `src/http/reports.rs:42:9`.
    ///
    /// It is known once [`crate::foundation::Configuration::run`] has
    /// installed logging, which records where each caught panic occurred.
    #[inline]
    pub fn location(&self) -> Option<&str> {
        self.location.as_deref()
    }
}

impl fmt::Display for PanicError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl StdError for PanicError {}

/// Where caught panics occurred.
///
/// Logging installs a panic hook that records the location of a panic the
/// framework catches, for its [`PanicError`], instead of printing it: the
/// error handler logs it. Panics outside the framework's boundaries reach the
/// previous hook.
pub(crate) mod panics {
    use std::cell::{Cell, RefCell};

    thread_local! {
        static CATCHING: Cell<u32> = const { Cell::new(0) };
        static LOCATION: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    /// Marks the current thread as catching panics until dropped.
    pub(crate) struct Catching(());

    impl Catching {
        pub(crate) fn enter() -> Self {
            CATCHING.set(CATCHING.get() + 1);
            Self(())
        }
    }

    impl Drop for Catching {
        fn drop(&mut self) {
            CATCHING.set(CATCHING.get().saturating_sub(1));
        }
    }

    /// Takes the location of the last panic the framework caught on this thread.
    pub(crate) fn take_location() -> Option<String> {
        LOCATION.take()
    }

    /// Records the location of each caught panic, and passes other panics to the previous hook.
    pub(crate) fn install_hook() {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if CATCHING.get() > 0 {
                LOCATION.set(info.location().map(ToString::to_string));
            } else {
                previous(info);
            }
        }));
    }
}

/// Finds the registered status of one error in a failure's source chain.
type StatusMapping = Box<dyn Fn(&(dyn StdError + 'static)) -> Option<StatusCode> + Send + Sync>;

/// The application's failure policy: its error handler, the statuses registered
/// for error types, and the input never flashed back to a form.
///
/// [`crate::foundation::Configuration::with_errors`] configures it once, and
/// every worker shares it.
///
/// ```rust
/// use kavi::{Application, http::StatusCode};
///
/// #[derive(Debug, thiserror::Error)]
/// #[error("the payment provider is unavailable")]
/// struct ProviderDown;
///
/// let configuration = Application::configure().with_errors(|errors, _config| {
///     errors.map::<ProviderDown>(StatusCode::SERVICE_UNAVAILABLE);
/// });
/// ```
pub struct ErrorConfig {
    handler: Arc<dyn ErrorHandler + Send + Sync>,
    /// Later registrations take precedence.
    statuses: Vec<StatusMapping>,
    /// Dot-notation paths of input that is never flashed to the session.
    #[cfg(feature = "session")]
    dont_flash: Vec<String>,
}

impl Default for ErrorConfig {
    fn default() -> Self {
        Self {
            handler: Arc::new(DefaultErrorHandler),
            statuses: Vec::new(),
            #[cfg(feature = "session")]
            dont_flash: Vec::new(),
        }
    }
}

impl fmt::Debug for ErrorConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ErrorConfig")
            .field("statuses", &self.statuses.len())
            .finish_non_exhaustive()
    }
}

impl ErrorConfig {
    /// Replaces the handler that reports and renders failures.
    ///
    /// It receives returned [`Error`] values, framework rejections such as
    /// `404` and `405`, and caught panics. The default handler logs server
    /// errors and renders the standard JSON body. The handler is shared by every
    /// worker, so it must be `Send + Sync`; reach worker services from it
    /// through [`crate::context::current`].
    pub fn handler(&mut self, handler: impl ErrorHandler + Send + Sync + 'static) -> &mut Self {
        self.handler = Arc::new(handler);
        self
    }

    /// Gives failures caused by `E` the status `E` reports through [`HttpStatus`].
    ///
    /// The application searches each failure's source chain, so a wrapped `E`
    /// also matches. A status chosen explicitly when the [`Error`] was built is
    /// never replaced. Later registrations take precedence over earlier ones and
    /// over the framework's own statuses.
    pub fn status<E: HttpStatus>(&mut self) -> &mut Self {
        self.statuses
            .push(Box::new(|error| error.downcast_ref::<E>().map(HttpStatus::status)));
        self
    }

    /// Gives failures caused by `E` a fixed status.
    ///
    /// Use this for error types from other crates, which cannot implement
    /// [`HttpStatus`] here, such as a database driver's error that should
    /// respond with `503 Service Unavailable`. Matching and precedence follow
    /// [`Self::status`].
    pub fn map<E: StdError + 'static>(&mut self, status: StatusCode) -> &mut Self {
        self.statuses
            .push(Box::new(move |error| error.is::<E>().then_some(status)));
        self
    }

    /// Never flashes these input fields to the session as old input, by
    /// dot-notation path such as `card.number`.
    ///
    /// The top-level `password`, `password_confirmation`, and
    /// `current_password` fields and uploaded files are never flashed
    /// already. Available with the `session` feature.
    #[cfg(feature = "session")]
    pub fn dont_flash<I, S>(&mut self, paths: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.dont_flash.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Returns the paths of input that is never flashed, beyond the password fields.
    #[cfg(feature = "session")]
    pub(crate) fn unflashed(&self) -> &[String] {
        &self.dont_flash
    }

    /// Resolves the failure's status, reports it if the handler agrees, and renders it.
    pub(crate) fn respond(&self, error: Error, request: &Request) -> Response {
        let error = self.report(error);
        #[cfg(feature = "views")]
        return crate::view::head::with_error_status(error.status_code(), || self.handler.render(error, request));
        #[cfg(not(feature = "views"))]
        self.handler.render(error, request)
    }

    /// Resolves the failure's status and reports it if the handler agrees.
    pub(crate) fn report(&self, mut error: Error) -> Error {
        error.resolve_status(|cause| self.statuses.iter().rev().find_map(|mapping| mapping(cause)));
        if self.handler.should_report(&error) {
            self.handler.report(&error);
        }
        error
    }
}
