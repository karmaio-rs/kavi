//! A worker's registry and how services are resolved from it.

use std::{
    any::{TypeId, type_name},
    cell::RefCell,
    fmt,
    rc::Rc,
    sync::Arc,
};

use karmaio::sync::local::OnceCell;

use crate::{Error, config::Config, context, http::Request};

use super::{
    Lifetime,
    descriptor::Build,
    table::Table,
    value::{Exposed, LocalShutdown, Resolved, ServiceRef, SharedValue, borrow},
};

/// The services of one worker, or of the process while shared services are built.
///
/// A worker's registry is built at startup and doesn't change after boot:
/// singletons are built eagerly in dependency order, lazy singletons on first
/// use, and scoped services once per unit of work, inside its context.
/// Handlers borrow services from it for the whole call. Nothing in it is
/// `Send`, locked, or atomic, except the values shared by every worker.
pub struct Services {
    table: Arc<Table>,
    config: Arc<Config>,
    states: Box<[State]>,
    /// Shutdowns of built worker services, in build order.
    shutdowns: RefCell<Vec<LocalShutdown>>,
    /// Shared values built by this registry, in build order.
    built: RefCell<Vec<(usize, Arc<dyn SharedValue>)>>,
}

enum State {
    /// Built before this registry existed.
    Ready(Exposed),
    /// Built once, eagerly at startup or on first use.
    Cell(OnceCell<Exposed>),
    /// Built once per unit of work, in its context.
    Scoped,
    /// Built by workers; the process registry can't reach it.
    Unavailable,
}

/// The services a handler declared, bound to their keys when the router was built.
///
/// Passed to [`crate::dispatch::Controller::handle`] and
/// [`crate::dispatch::Middleware::handle`]. Resolve them through
/// [`Self::injector`], by their position in the handler's requirement list.
#[derive(Clone, Copy)]
pub struct Dependencies<'s> {
    services: &'s Services,
    keys: &'s [usize],
}

impl<'s> Dependencies<'s> {
    pub(crate) fn new(services: &'s Services, keys: &'s [usize]) -> Self {
        Self { services, keys }
    }

    /// Prepares to resolve this handler's dependencies for one request.
    ///
    /// Scoped factories that take the request receive this one.
    #[inline]
    pub fn injector<'r>(self, request: &'r Request) -> Injector<'s, 'r> {
        Injector {
            services: self.services,
            keys: self.keys,
            resolution: Resolution {
                request: Some(request),
                chain: None,
                requester: None,
            },
        }
    }

    /// Returns the worker's registry.
    #[inline]
    pub fn services(&self) -> &'s Services {
        self.services
    }
}

/// Resolves declared dependencies by their position in a requirement list.
///
/// Generated controllers, middleware, and factories call [`Self::get`] for
/// each parameter. Services are borrowed for `'s`, the life of the registry,
/// independently of the request borrowed for `'r`.
pub struct Injector<'s, 'r> {
    services: &'s Services,
    keys: &'s [usize],
    resolution: Resolution<'r>,
}

impl<'s, 'r> Injector<'s, 'r> {
    /// Resolves the dependency declared at `position`.
    ///
    /// # Errors
    /// Returns the failure of a lazy or scoped factory that ran, or an
    /// internal error when `position` doesn't declare a `T`.
    pub async fn get<T: ?Sized + 'static>(&self, position: usize) -> Result<Resolved<'s, T>, Error> {
        let Some(&key) = self.keys.get(position) else {
            return Err(Error::internal(Unbound {
                requested: type_name::<T>(),
            }));
        };
        self.services.resolve::<T>(key, self.resolution).await
    }

    /// Returns the request, for scoped factories that take it.
    ///
    /// # Errors
    /// Returns an internal error outside requests, such as when a scoped
    /// service that takes the request is resolved in a boot hook.
    pub fn request(&self) -> Result<&'r Request, Error> {
        self.resolution.request.ok_or_else(|| Error::internal(NoRequest))
    }

    pub(crate) fn into_resolver(self) -> Resolver<'r>
    where
        's: 'r,
    {
        Resolver {
            services: self.services,
            resolution: self.resolution,
        }
    }
}

/// Resolves services by type, for closures registered with `singleton_with` and similar.
///
/// Each lookup is checked when it happens: a closure can't reach a service
/// that lives shorter than its own binding, and a loop between closures is
/// reported instead of waiting forever.
pub struct Resolver<'a> {
    services: &'a Services,
    resolution: Resolution<'a>,
}

impl<'a> Resolver<'a> {
    /// Resolves the service registered for `T`.
    ///
    /// # Errors
    /// Returns an error when nothing registers `T`, when `T` lives shorter
    /// than the binding asking for it, or when building `T` fails.
    pub async fn get<T: ?Sized + 'static>(&self) -> Result<Resolved<'a, T>, Error> {
        let key = self.services.key_of::<T>()?;
        self.services.resolve::<T>(key, self.resolution).await
    }

    /// Resolves the service registered for `T` as an owned handle, which may
    /// outlive the closure.
    ///
    /// # Errors
    /// Returns the errors [`Self::get`] does.
    pub async fn owned<T: ?Sized + 'static>(&self) -> Result<ServiceRef<T>, Error> {
        let key = self.services.key_of::<T>()?;
        self.services.owned_with::<T>(key, self.resolution).await
    }

    /// Returns the loaded configuration.
    #[inline]
    pub fn config(&self) -> &'a Config {
        &self.services.config
    }
}

/// Who is asking for a service, and on whose behalf.
#[derive(Clone, Copy)]
struct Resolution<'r> {
    request: Option<&'r Request>,
    chain: Option<&'r Chain<'r>>,
    /// The binding whose factory is resolving, for runtime lifetime checks.
    requester: Option<usize>,
}

impl Resolution<'_> {
    const ROOT: Resolution<'static> = Resolution {
        request: None,
        chain: None,
        requester: None,
    };
}

/// The bindings currently being built, innermost first.
struct Chain<'a> {
    binding: usize,
    parent: Option<&'a Chain<'a>>,
}

impl Chain<'_> {
    fn contains(&self, binding: usize) -> bool {
        std::iter::successors(Some(self), |chain| chain.parent).any(|chain| chain.binding == binding)
    }
}

/// A binding's exposures: borrowed from the registry, or held by a context.
enum Exposure<'s> {
    Borrowed(&'s Exposed),
    Scoped(Rc<OnceCell<Exposed>>),
}

impl Services {
    fn new(table: Arc<Table>, config: Arc<Config>, state: impl Fn(usize, &Build, Lifetime) -> State) -> Self {
        let states = table
            .bindings
            .iter()
            .enumerate()
            .map(|(index, binding)| state(index, &binding.build, binding.lifetime))
            .collect();
        Self {
            table,
            config,
            states,
            shutdowns: RefCell::default(),
            built: RefCell::default(),
        }
    }

    /// Creates the process registry, in which shared services are built.
    pub(crate) fn process(table: Arc<Table>, config: Arc<Config>) -> Self {
        Self::new(table, config, |_, build, _| match build {
            Build::Ready(value) => State::Ready(value.expose()),
            Build::Shared(_) => State::Cell(OnceCell::new()),
            Build::Local(_) => State::Unavailable,
        })
    }

    /// Creates a worker registry around the values the process built.
    pub(crate) fn worker(table: Arc<Table>, config: Arc<Config>, shared: &[Option<Arc<dyn SharedValue>>]) -> Self {
        Self::new(table, config, |index, build, lifetime| match (build, &shared[index]) {
            (Build::Ready(value), _) | (Build::Shared(_), Some(value)) => State::Ready(value.expose()),
            (Build::Shared(_), None) => State::Unavailable,
            (Build::Local(_), _) if lifetime == Lifetime::Scoped => State::Scoped,
            (Build::Local(_), _) => State::Cell(OnceCell::new()),
        })
    }

    /// Builds every shared service, in registration order.
    ///
    /// # Errors
    /// Returns the first failure, with the failing service as context.
    pub(crate) async fn build_shared(&self) -> Result<(), Error> {
        self.build_where(|binding| binding.lifetime == Lifetime::Shared).await
    }

    /// Builds every eager singleton, in registration order.
    ///
    /// # Errors
    /// Returns the first failure, with the failing service as context.
    pub(crate) async fn build_singletons(&self) -> Result<(), Error> {
        self.build_where(|binding| binding.lifetime == Lifetime::Singleton && !binding.lazy)
            .await
    }

    async fn build_where(&self, eager: impl Fn(&super::table::Binding) -> bool) -> Result<(), Error> {
        for (index, binding) in self.table.bindings.iter().enumerate() {
            if eager(binding) {
                self.exposure(index, Resolution::ROOT).await?;
            }
        }
        Ok(())
    }

    /// Returns the shared values this registry built, by binding, and their build order.
    pub(crate) fn into_shared(self) -> (Vec<Option<Arc<dyn SharedValue>>>, Vec<usize>) {
        let mut values = vec![None; self.table.bindings.len()];
        let mut order = Vec::new();
        for (binding, value) in self.built.into_inner() {
            values[binding] = Some(value);
            order.push(binding);
        }
        (values, order)
    }

    /// Shuts down every built worker service that registered a shutdown, newest first.
    pub(crate) async fn shutdown(&self) {
        loop {
            let Some(shutdown) = self.shutdowns.borrow_mut().pop() else {
                break;
            };
            shutdown().await;
        }
    }

    /// Returns the loaded configuration.
    #[inline]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Returns whether a service is registered for `T`.
    #[inline]
    pub fn contains<T: ?Sized + 'static>(&self) -> bool {
        self.table.key(TypeId::of::<T>()).is_some()
    }

    /// Resolves the service registered for `T`.
    ///
    /// Use it in boot hooks. Handlers and factories declare their services as
    /// parameters instead, so they are checked when the application is built.
    ///
    /// # Errors
    /// Returns an error when nothing registers `T`, or when building it fails.
    pub async fn get<T: ?Sized + 'static>(&self) -> Result<Resolved<'_, T>, Error> {
        let key = self.key_of::<T>()?;
        self.resolve::<T>(key, Resolution::ROOT).await
    }

    /// Resolves the service registered for `T` as an owned handle.
    ///
    /// # Errors
    /// Returns an error when nothing registers `T`, or when building it fails.
    pub async fn owned<T: ?Sized + 'static>(&self) -> Result<ServiceRef<T>, Error> {
        let key = self.key_of::<T>()?;
        self.owned_with::<T>(key, Resolution::ROOT).await
    }

    async fn owned_with<T: ?Sized + 'static>(
        &self,
        key: usize,
        resolution: Resolution<'_>,
    ) -> Result<ServiceRef<T>, Error> {
        let exposure = self.exposure(self.table.keys[key].binding, resolution).await?;
        let found = match &exposure {
            Exposure::Borrowed(exposed) => exposed.get(TypeId::of::<T>()).and_then(ServiceRef::from_exposure),
            Exposure::Scoped(cell) => cell
                .get()
                .and_then(|exposed| exposed.get(TypeId::of::<T>()))
                .and_then(ServiceRef::from_exposure),
        };
        found.ok_or_else(|| self.mismatch::<T>(key))
    }

    /// Returns an already-built service registered for `T`, without building anything.
    ///
    /// Instances, config sections, shared services, and built singletons are
    /// available; a lazy singleton that hasn't been used yet and scoped
    /// services are not.
    ///
    /// # Errors
    /// Returns an error when nothing registers `T`, or when it isn't built.
    #[cfg(feature = "views")]
    pub(crate) fn built<T: ?Sized + 'static>(&self) -> Result<ServiceRef<T>, Error> {
        let key = self.key_of::<T>()?;
        let binding = self.table.keys[key].binding;
        let exposed = match &self.states[binding] {
            State::Ready(exposed) => Some(exposed),
            State::Cell(cell) => cell.get(),
            State::Scoped | State::Unavailable => None,
        }
        .ok_or_else(|| {
            Error::internal(NotBuilt {
                service: self.table.bindings[binding].name,
            })
        })?;
        exposed
            .get(TypeId::of::<T>())
            .and_then(ServiceRef::from_exposure)
            .ok_or_else(|| self.mismatch::<T>(key))
    }

    /// Returns the key `T` resolves through.
    pub(crate) fn key_of<T: ?Sized + 'static>(&self) -> Result<usize, Error> {
        self.table.key(TypeId::of::<T>()).ok_or_else(|| {
            Error::internal(Unregistered {
                service: type_name::<T>(),
            })
        })
    }

    /// Returns the key a requirement resolves through, when it is registered.
    #[inline]
    pub(crate) fn key(&self, type_id: TypeId) -> Option<usize> {
        self.table.key(type_id)
    }

    async fn resolve<T: ?Sized + 'static>(
        &self,
        key: usize,
        resolution: Resolution<'_>,
    ) -> Result<Resolved<'_, T>, Error> {
        let exposure = self.exposure(self.table.keys[key].binding, resolution).await?;
        let found = match exposure {
            Exposure::Borrowed(exposed) => exposed
                .get(TypeId::of::<T>())
                .and_then(borrow::<T>)
                .map(Resolved::Borrowed),
            Exposure::Scoped(cell) => cell
                .get()
                .and_then(|exposed| exposed.get(TypeId::of::<T>()))
                .and_then(ServiceRef::from_exposure)
                .map(Resolved::Owned),
        };
        found.ok_or_else(|| self.mismatch::<T>(key))
    }

    fn mismatch<T: ?Sized + 'static>(&self, key: usize) -> Error {
        Error::internal(Mismatch {
            requested: type_name::<T>(),
            registered: self.table.keys[key].requirement.type_name(),
        })
    }

    async fn exposure(&self, binding: usize, resolution: Resolution<'_>) -> Result<Exposure<'_>, Error> {
        let target = &self.table.bindings[binding];
        if let Some(requester) = resolution.requester {
            let requester = &self.table.bindings[requester];
            if !requester.lifetime.may_depend_on(target.lifetime) {
                return Err(Error::internal(Captive {
                    service: requester.name,
                    lifetime: requester.lifetime,
                    dependency: target.name,
                    dependency_lifetime: target.lifetime,
                }));
            }
        }
        match &self.states[binding] {
            State::Ready(exposed) => Ok(Exposure::Borrowed(exposed)),
            State::Cell(cell) => {
                if let Some(exposed) = cell.get() {
                    return Ok(Exposure::Borrowed(exposed));
                }
                self.check_cycle(binding, resolution)?;
                let exposed = cell.get_or_try_init(|| self.build(binding, resolution)).await?;
                Ok(Exposure::Borrowed(exposed))
            }
            State::Scoped => {
                let context =
                    context::installed().ok_or_else(|| Error::internal(NoUnitOfWork { service: target.name }))?;
                let cell = context.scoped(binding);
                if cell.get().is_none() {
                    self.check_cycle(binding, resolution)?;
                    cell.get_or_try_init(|| self.build(binding, resolution)).await?;
                }
                Ok(Exposure::Scoped(cell))
            }
            State::Unavailable => Err(Error::internal(Unavailable { service: target.name })),
        }
    }

    fn check_cycle(&self, binding: usize, resolution: Resolution<'_>) -> Result<(), Error> {
        match resolution.chain {
            Some(chain) if chain.contains(binding) => {
                let mut path: Vec<_> = std::iter::successors(Some(chain), |chain| chain.parent)
                    .map(|chain| self.table.bindings[chain.binding].name)
                    .collect();
                path.reverse();
                path.push(self.table.bindings[binding].name);
                Err(Error::internal(Cycle { path }))
            }
            _ => Ok(()),
        }
    }

    async fn build(&self, binding: usize, resolution: Resolution<'_>) -> Result<Exposed, Error> {
        let target = &self.table.bindings[binding];
        let chain = Chain {
            binding,
            parent: resolution.chain,
        };
        let injector = Injector {
            services: self,
            keys: &target.dependencies,
            resolution: Resolution {
                // Only scoped factories see the request; a singleton outlives it.
                request: resolution.request.filter(|_| target.lifetime == Lifetime::Scoped),
                chain: Some(&chain),
                requester: Some(binding),
            },
        };
        let failed = |error: Error| error.context(format_args!("building the service `{}`", target.name));
        match &target.build {
            Build::Local(builder) => {
                let built = builder.build(injector).await.map_err(failed)?;
                if let Some(shutdown) = built.shutdown {
                    self.shutdowns.borrow_mut().push(shutdown);
                }
                Ok(built.exposed)
            }
            Build::Shared(builder) => {
                let value = builder.build(injector).await.map_err(failed)?;
                let exposed = value.expose();
                self.built.borrow_mut().push((binding, value));
                Ok(exposed)
            }
            Build::Ready(value) => Ok(value.expose()),
        }
    }
}

impl fmt::Debug for Services {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_list()
            .entries(self.table.bindings.iter().map(|binding| binding.name))
            .finish()
    }
}

/// A position a handler or factory never declared.
#[derive(Debug, thiserror::Error)]
#[error("`{requested}` was resolved at a position its requirement list doesn't declare")]
struct Unbound {
    requested: &'static str,
}

/// A type that no binding exposes.
#[derive(Debug, thiserror::Error)]
#[error("`{service}` is not registered")]
pub(crate) struct Unregistered {
    pub(crate) service: &'static str,
}

/// A resolved type that doesn't match its key.
#[derive(Debug, thiserror::Error)]
#[error("`{requested}` was resolved through the key for `{registered}`")]
struct Mismatch {
    requested: &'static str,
    registered: &'static str,
}

/// A service read synchronously before it was built.
#[cfg(feature = "views")]
#[derive(Debug, thiserror::Error)]
#[error("`{service}` hasn't been built yet")]
struct NotBuilt {
    service: &'static str,
}

/// A request-taking scoped factory resolved outside a request.
#[derive(Debug, thiserror::Error)]
#[error("this scoped service takes the request, but it was resolved outside a request")]
struct NoRequest;

/// A scoped service resolved outside every unit of work.
#[derive(Debug, thiserror::Error)]
#[error("the scoped service `{service}` was resolved outside a unit of work")]
struct NoUnitOfWork {
    service: &'static str,
}

/// A per-worker service resolved while the process builds shared services.
#[derive(Debug, thiserror::Error)]
#[error("`{service}` is built on each worker, so a shared service can't depend on it")]
struct Unavailable {
    service: &'static str,
}

/// A closure that reached a service living shorter than its own binding.
#[derive(Debug, thiserror::Error)]
#[error("`{service}` is {lifetime} but resolved `{dependency}`, which is {dependency_lifetime}")]
struct Captive {
    service: &'static str,
    lifetime: Lifetime,
    dependency: &'static str,
    dependency_lifetime: Lifetime,
}

/// Closures that resolve each other in a loop.
#[derive(Debug, thiserror::Error)]
#[error("services depend on each other in a cycle: {}", .path.join(" → "))]
struct Cycle {
    path: Vec<&'static str>,
}

/// Erases a scoped exposure cell for storage in a context.
pub(crate) type ScopedCell = Rc<OnceCell<Exposed>>;
