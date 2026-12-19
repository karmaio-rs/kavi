//! The ambient context of the unit of work running on this worker.
//!
//! Every unit of work runs inside a [`Context`]: each request, each provider's
//! `boot` hook, the application's `booted` hook, every future passed to
//! [`crate::Application::scope`], and each worker service's factory. The application installs the context around
//! each poll of that work, so code anywhere below it, such as an extractor, a
//! model method, or a helper, reaches it through [`current`] without a new
//! parameter. A streaming response body keeps the request's context installed
//! while it is polled, and [`crate::task::spawn_local`] carries it into
//! spawned tasks.
//!
//! A context holds typed values for its unit of work ([`Context::insert`]),
//! memoized computations ([`Context::once`]), named serializable [`Values`],
//! and, for a request, a description of that request ([`Context::request`]).
//! It lives as long as its work: until the response body finishes for a
//! request, and until the last spawned task carrying it ends.
//!
//! ```rust
//! use kavi::{Error, context, dispatch::controller};
//! use kavi::http::{Request, RequestExt};
//!
//! struct Tenant(String);
//!
//! #[controller]
//! async fn dashboard(request: &mut Request) -> Result<String, Error> {
//!     let cx = context::current()?;
//!     let host = request.authority().map_or("", |authority| authority.host());
//!     cx.insert(Tenant(host.to_owned()));
//!     let tenant = cx.get::<Tenant>().expect("inserted above");
//!     Ok(format!("Welcome to {}", tenant.0))
//! }
//! ```
//!
//! A context never leaves its worker. It needs neither `Send` nor `Sync`, and
//! neither do the values it holds.

mod memo;
mod scope;
mod values;

use std::{
    any::{Any, TypeId},
    cell::{OnceCell, RefCell},
    collections::HashMap,
    fmt,
    future::Future,
    hash::Hash,
    net::IpAddr,
    panic::Location,
    rc::Rc,
};

use crate::{
    Error,
    foundation::AppParts,
    http::{Method, RequestContext, Uri},
    routing::{Captured, CurrentRoute, Matched},
    service::{Frame, ScopedCell},
};

use memo::{Memo, MemoCell, MemoKey};

pub(crate) use scope::{installed, sync, within};
pub use values::Values;

/// The state of one unit of work: a request, a boot hook, or a scope.
///
/// Obtain the current context with [`current`]. Values inserted into it are
/// visible to everything else running in the same unit of work, including
/// spawned tasks that carry it, and are dropped with the context.
pub struct Context {
    app: Rc<AppParts>,
    request: Option<RequestInfo>,
    /// The route recognized for the request, set once during dispatch.
    route: OnceCell<Matched>,
    slots: RefCell<HashMap<TypeId, Rc<dyn Any>>>,
    memos: RefCell<HashMap<MemoKey, MemoCell>>,
    /// Scoped services built for this unit of work, by binding.
    scoped: RefCell<HashMap<usize, ScopedCell>>,
    values: RefCell<Values>,
    /// The connection controls that came with the request, until taken.
    connection: RefCell<Option<RequestContext>>,
    /// The request's ID, once the `request_id` middleware chose it.
    request_id: RefCell<Option<Rc<str>>>,
    /// The request's `tracing` span, which stays disabled until a layer
    /// wants it.
    span: OnceCell<tracing::Span>,
    /// The worker service whose factory this context runs, if it is a build context.
    build: Option<Rc<Frame>>,
}

/// A description of the request a context belongs to.
///
/// It is captured when the request enters the application, before any
/// middleware runs, so it describes the request as the client sent it.
#[derive(Clone, Debug)]
pub struct RequestInfo {
    method: Method,
    uri: Uri,
    origin: Option<Uri>,
    ip: Option<IpAddr>,
}

impl RequestInfo {
    pub(crate) fn new(method: Method, uri: Uri, origin: Option<Uri>, ip: Option<IpAddr>) -> Self {
        Self {
            method,
            uri,
            origin,
            ip,
        }
    }

    /// Returns the client's IP address, honoring trusted proxies.
    ///
    /// Unix-socket and in-memory connections have none.
    #[inline]
    pub fn ip(&self) -> Option<IpAddr> {
        self.ip
    }

    /// Returns the request's HTTP(S) origin, such as `https://example.com`,
    /// when its scheme and host are known, honoring trusted proxies.
    #[inline]
    pub fn origin(&self) -> Option<&Uri> {
        self.origin.as_ref()
    }

    /// Returns the request method.
    #[inline]
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// Returns the request target as the client sent it.
    #[inline]
    pub fn uri(&self) -> &Uri {
        &self.uri
    }
}

/// No context is installed on this worker for the current poll.
///
/// Code reaches this only when it runs outside every unit of work: before the
/// application is built, in a task spawned with Karmaio's own `spawn_local`
/// instead of [`crate::task::spawn_local`], or on another thread.
#[derive(Debug, thiserror::Error)]
#[error(
    "no Kavi context is active; run this inside a request, a boot hook, or `Application::scope`, and spawn tasks with `kavi::task::spawn_local`"
)]
pub struct NoContext;

/// Returns the context of the unit of work currently being polled.
///
/// # Errors
/// Returns an internal [`Error`] with a [`NoContext`] source outside every
/// unit of work.
#[track_caller]
pub fn current() -> Result<Rc<Context>, Error> {
    scope::installed().ok_or_else(|| Error::internal(NoContext))
}

impl Context {
    /// Creates the context of one unit of work.
    pub(crate) fn new(app: Rc<AppParts>, request: Option<RequestInfo>) -> Rc<Self> {
        Self::with_build(app, request, None)
    }

    /// Creates the context a worker service's factory runs in.
    ///
    /// A worker service outlives every request, so its factory never sees one:
    /// it gets a context of its own, whether it is built at startup or on
    /// first use.
    pub(crate) fn building(app: Rc<AppParts>, frame: Rc<Frame>) -> Rc<Self> {
        Self::with_build(app, None, Some(frame))
    }

    fn with_build(app: Rc<AppParts>, request: Option<RequestInfo>, build: Option<Rc<Frame>>) -> Rc<Self> {
        Rc::new(Self {
            app,
            request,
            route: OnceCell::new(),
            slots: RefCell::default(),
            memos: RefCell::default(),
            scoped: RefCell::default(),
            values: RefCell::default(),
            connection: RefCell::default(),
            request_id: RefCell::default(),
            span: OnceCell::new(),
            build,
        })
    }

    /// Returns the build this context runs, for checking the factory's ambient lookups.
    pub(crate) fn build_frame(&self) -> Option<Rc<Frame>> {
        self.build.clone()
    }

    /// Stores the connection controls that came with this context's request.
    pub(crate) fn set_connection(&self, connection: RequestContext) {
        *self.connection.borrow_mut() = Some(connection);
    }

    /// Returns the cell holding this unit of work's instance of a scoped binding.
    pub(crate) fn scoped(&self, binding: usize) -> ScopedCell {
        Rc::clone(self.scoped.borrow_mut().entry(binding).or_default())
    }

    /// Returns the worker's application parts this unit of work runs against.
    #[inline]
    pub(crate) fn app(&self) -> &AppParts {
        &self.app
    }

    /// Returns the request this context belongs to, or `None` outside requests.
    #[inline]
    pub fn request(&self) -> Option<&RequestInfo> {
        self.request.as_ref()
    }

    /// Returns whether this context belongs to a request.
    #[inline]
    pub fn is_request(&self) -> bool {
        self.request.is_some()
    }

    /// Returns the route selected for this request.
    ///
    /// It is set once the request is routed, before route middleware runs, so
    /// route middleware and the controller always see it. It is `None` in
    /// application middleware before routing, for the fallback and requests
    /// no route matched, and outside requests.
    #[inline]
    pub fn route(&self) -> Option<CurrentRoute<'_>> {
        self.route.get().and_then(|matched| self.app.routes.current(matched))
    }

    /// Returns the captures of the request's route, or of the fallback that
    /// handles it, which are its group's domain and prefix captures.
    #[inline]
    pub(crate) fn captured(&self) -> Option<Captured<'_>> {
        self.route.get().map(|matched| self.app.routes.captured(matched))
    }

    /// Records the route or fallback recognized for the request.
    pub(crate) fn set_route(&self, matched: Matched) {
        if self.route.set(matched).is_err() {
            unreachable!("a request is routed once");
        }
        if let (Some(span), Some(route), Some(request)) = (self.span.get(), self.route(), self.request())
            && !span.is_disabled()
        {
            crate::logging::record_route(span, request.method(), route.pattern().as_str());
        }
    }

    /// Returns the request's ID, once the `request_id` middleware chose it.
    pub fn request_id(&self) -> Option<Rc<str>> {
        self.request_id.borrow().clone()
    }

    /// Records the request's ID, for its log lines.
    pub(crate) fn set_request_id(&self, id: &str) {
        *self.request_id.borrow_mut() = Some(Rc::from(id));
    }

    /// Returns the request's `tracing` span.
    pub(crate) fn span(&self) -> Option<&tracing::Span> {
        self.span.get()
    }

    /// Records the request's `tracing` span.
    pub(crate) fn set_span(&self, span: tracing::Span) {
        let _ = self.span.set(span);
    }

    /// Takes the connection controls that came with this request.
    ///
    /// They're present for requests served through
    /// [`crate::Application::http_service`], until the first call takes them.
    /// Use them to claim a protocol upgrade, send an informational response
    /// such as `103 Early Hints`, or close the connection after this exchange.
    /// Returns `None` outside such a request, or once they were taken.
    pub fn take_request_context(&self) -> Option<RequestContext> {
        self.connection.borrow_mut().take()
    }

    /// Asks the connection to close after this exchange instead of reading another request.
    ///
    /// Returns `false` when this context has no connection controls, either
    /// because the request didn't come through
    /// [`crate::Application::http_service`] or because they were taken.
    pub fn close_connection(&self) -> bool {
        match self.connection.borrow().as_ref() {
            Some(connection) => {
                connection.close_connection();
                true
            }
            None => false,
        }
    }

    /// Stores a typed value for this unit of work and returns the value it replaces.
    ///
    /// Values are identified by their type. Use a newtype to store several
    /// values of the same underlying type.
    pub fn insert<T: 'static>(&self, value: T) -> Option<Rc<T>> {
        let previous = self.slots.borrow_mut().insert(TypeId::of::<T>(), Rc::new(value));
        previous.and_then(downcast)
    }

    /// Returns the stored value of type `T`.
    pub fn get<T: 'static>(&self) -> Option<Rc<T>> {
        self.slots.borrow().get(&TypeId::of::<T>()).cloned().and_then(downcast)
    }

    /// Returns the stored value of type `T`, storing the result of `init` first if there is none.
    ///
    /// `init` runs without the context borrowed, so it may read or insert
    /// other values. If it inserts a `T` itself, that value is replaced.
    pub fn get_or_insert_with<T: 'static>(&self, init: impl FnOnce() -> T) -> Rc<T> {
        if let Some(value) = self.get::<T>() {
            return value;
        }
        let value = Rc::new(init());
        self.slots
            .borrow_mut()
            .insert(TypeId::of::<T>(), Rc::clone(&value) as Rc<dyn Any>);
        value
    }

    /// Returns whether a value of type `T` is stored.
    pub fn contains<T: 'static>(&self) -> bool {
        self.slots.borrow().contains_key(&TypeId::of::<T>())
    }

    /// Removes and returns the stored value of type `T`.
    ///
    /// Callers that obtained the value earlier keep their `Rc`.
    pub fn remove<T: 'static>(&self) -> Option<Rc<T>> {
        self.slots.borrow_mut().remove(&TypeId::of::<T>()).and_then(downcast)
    }

    /// Computes a value of type `T` once for this unit of work, at this call site.
    ///
    /// Each call site memoizes on its own, so two places that compute a
    /// value of the same type never share a result. Everything else the
    /// value depends on must be the same on every call: pass varying inputs,
    /// such as an ID, as the key of [`Self::once_for`] instead of capturing
    /// them, because a captured input isn't part of what identifies the
    /// result. A call inside a helper function is one call site, so every
    /// caller of the helper shares its result.
    ///
    /// The first caller runs `init`; callers arriving while it runs wait for
    /// it and share its result, and later callers receive the stored result
    /// immediately. No lock is involved: the waiting happens on the worker.
    /// A failure is remembered too, so every caller sees the same error. If
    /// the running computation is dropped or panics, the next waiting caller
    /// starts it again.
    ///
    /// ```rust
    /// # use kavi::{Error, context};
    /// # struct User;
    /// # async fn find_user() -> Result<User, Error> { Ok(User) }
    /// # async fn example() -> Result<(), Error> {
    /// let user = context::current()?.once::<User, _>(async || find_user().await).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// Returns a clone of the failure `init` returned, for every caller.
    #[track_caller]
    pub fn once<T: 'static, E: Into<Error>>(
        &self,
        init: impl AsyncFnOnce() -> Result<T, E>,
    ) -> impl Future<Output = Result<Rc<T>, Error>> {
        self.memoize::<T, E>(MemoKey::new::<T>(Location::caller()), init)
    }

    /// Computes a value of type `T` once for each distinct `key` in this unit of work, at this call site.
    ///
    /// Keys are compared by value. Call sites, waiting, sharing, and failure
    /// behave as in [`Self::once`].
    ///
    /// # Errors
    /// Returns a clone of the failure `init` returned for this key, for every caller.
    #[track_caller]
    pub fn once_for<T: 'static, E: Into<Error>, K: Hash + Eq + 'static>(
        &self,
        key: K,
        init: impl AsyncFnOnce() -> Result<T, E>,
    ) -> impl Future<Output = Result<Rc<T>, Error>> {
        self.memoize::<T, E>(MemoKey::with::<T, K>(Location::caller(), key), init)
    }

    async fn memoize<T: 'static, E: Into<Error>>(
        &self,
        key: MemoKey,
        init: impl AsyncFnOnce() -> Result<T, E>,
    ) -> Result<Rc<T>, Error> {
        // Clone the cell out of the map, so no borrow is held while waiting.
        let cell = Rc::clone(self.memos.borrow_mut().entry(key).or_default());
        let memo: &Memo = cell
            .get_or_init(|| async move {
                match init().await {
                    Ok(value) => Ok(Rc::new(value) as Rc<dyn Any>),
                    Err(error) => Err(error.into()),
                }
            })
            .await;
        match memo {
            Ok(value) => Ok(Rc::clone(value)
                .downcast::<T>()
                .expect("memo keys include the output type")),
            Err(error) => Err(error.clone()),
        }
    }

    /// Sets a named, serializable value describing this unit of work.
    ///
    /// Every log line written during the work carries it, after the line's
    /// own fields. Use [`Self::set_hidden_value`] for a value logs leave out.
    ///
    /// # Errors
    /// Returns the serialization failure when `value` can't be represented as JSON.
    pub fn set_value(&self, key: impl Into<String>, value: impl serde::Serialize) -> Result<(), Error> {
        self.values.borrow_mut().set(key, value)?;
        Ok(())
    }

    /// Sets a named value that the application can read but that log lines leave out.
    ///
    /// Use it for values such as a token that identify the work without
    /// belonging in logs.
    ///
    /// # Errors
    /// Returns the serialization failure when `value` can't be represented as JSON.
    pub fn set_hidden_value(&self, key: impl Into<String>, value: impl serde::Serialize) -> Result<(), Error> {
        self.values.borrow_mut().set_hidden(key, value)?;
        Ok(())
    }

    /// Runs `f` with the values log lines carry, without cloning them.
    pub(crate) fn with_values<R>(&self, f: impl FnOnce(&Values) -> R) -> R {
        f(&self.values.borrow())
    }

    /// Returns the named value set for `key`.
    pub fn value(&self, key: &str) -> Option<serde_json::Value> {
        self.values.borrow().get(key).cloned()
    }

    /// Returns a snapshot of every named value.
    pub fn values(&self) -> Values {
        self.values.borrow().clone()
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Context")
            .field("request", &self.request)
            .field("values", &self.values.borrow())
            .finish_non_exhaustive()
    }
}

/// Recovers a slot's typed value; slots are keyed by the type they store.
fn downcast<T: 'static>(value: Rc<dyn Any>) -> Option<Rc<T>> {
    value.downcast::<T>().ok()
}
