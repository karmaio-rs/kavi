//! Registration, key ownership, and the checks that run before anything is built.

use std::{
    any::{TypeId, type_name},
    collections::HashMap,
    fmt,
    panic::Location,
    sync::Arc,
};

use crate::{Error, config::Config};

use super::{
    Factory, Lifetime, Requirement, Resolver,
    descriptor::{Build, Descriptor},
};

/// Registers services while the application starts, once per process.
///
/// Providers receive one in `Provider::register`, and the application in
/// `with_services`. Registration order matters: the framework registers
/// first, then packages, then the application, and the latest registration
/// that exposes a type owns it. Registering a type that an earlier binding
/// was built for replaces that binding entirely.
///
/// ```rust
/// use std::sync::Arc;
/// use kavi::{Error, service::Registrar};
///
/// pub struct Mailer;
/// pub struct Limits { pub per_minute: u32 }
///
/// #[kavi::service::singleton]
/// async fn mailer() -> Result<Mailer, Error> {
///     Ok(Mailer)
/// }
///
/// fn register(services: &mut Registrar<'_>) {
///     services.add(mailer());
///     services.instance(Limits { per_minute: 60 });
/// }
/// ```
pub struct Registrar<'a> {
    config: &'a Config,
    pending: &'a mut Vec<Pending>,
    origin: &'static str,
}

/// One registration, in order.
pub(crate) struct Pending {
    descriptor: Descriptor,
    origin: &'static str,
    location: &'static Location<'static>,
}

impl<'a> Registrar<'a> {
    pub(crate) fn new(config: &'a Config, pending: &'a mut Vec<Pending>, origin: &'static str) -> Self {
        Self {
            config,
            pending,
            origin,
        }
    }

    /// Returns the loaded configuration, so registration can depend on it.
    #[inline]
    pub fn config(&self) -> &Config {
        self.config
    }

    /// Registers a factory declared with `#[kavi::service::singleton]`, `#[kavi::service::scoped]`, or `#[kavi::service::shared]`.
    ///
    /// Pass the factory by calling it: `services.add(stripe())`.
    #[track_caller]
    pub fn add(&mut self, factory: impl Factory) -> &mut Self {
        self.push(factory.descriptor())
    }

    /// Registers an already-built value, shared by every worker.
    ///
    /// The value is injected as `&T` or, with `#[dependency(clone)]`, as `Arc<T>`.
    #[track_caller]
    pub fn instance<T: Send + Sync + 'static>(&mut self, value: T) -> &mut Self {
        self.push(Descriptor::instance(type_name::<T>(), Arc::new(value)))
    }

    /// Registers a per-core service built by a closure, eagerly on every worker.
    ///
    /// This is the escape hatch for services that a typed factory can't
    /// describe. The closure resolves its dependencies through the
    /// [`Resolver`] while it runs, so they are checked then, still before the
    /// application serves anything.
    #[track_caller]
    pub fn singleton_with<T: 'static>(
        &mut self,
        build: impl for<'r> AsyncFn(&'r Resolver<'r>) -> Result<T, Error> + Send + Sync + 'static,
    ) -> &mut Self {
        self.push(Descriptor::closure(type_name::<T>(), Lifetime::Singleton, build))
    }

    /// Registers a per-unit-of-work service built by a closure on first use.
    ///
    /// Its dependencies are resolved when it first runs.
    #[track_caller]
    pub fn scoped_with<T: 'static>(
        &mut self,
        build: impl for<'r> AsyncFn(&'r Resolver<'r>) -> Result<T, Error> + Send + Sync + 'static,
    ) -> &mut Self {
        self.push(Descriptor::closure(type_name::<T>(), Lifetime::Scoped, build))
    }

    /// Registers a per-process service built by a closure before the workers start.
    #[track_caller]
    pub fn shared_with<T: Send + Sync + 'static>(
        &mut self,
        build: impl for<'r> AsyncFn(&'r Resolver<'r>) -> Result<T, Error> + Send + Sync + 'static,
    ) -> &mut Self {
        self.push(Descriptor::shared_closure(type_name::<T>(), build))
    }

    /// Replaces the binding for `T` with a value `make` builds on each worker.
    ///
    /// Use it in tests to install a fake: `services.swap::<Stripe>(Stripe::fake)`.
    /// The fake need not be `Send`, because each worker builds its own. When
    /// the replaced binding was shared by every worker, the fake is injected
    /// through `Arc<T>` as the original was. Shared services can't depend on
    /// a per-worker fake: swap their dependencies with [`Self::swap_shared`].
    #[track_caller]
    pub fn swap<T: 'static>(&mut self, make: impl Fn() -> T + Send + Sync + 'static) -> &mut Self {
        self.push(Descriptor::swap(make))
    }

    /// Replaces whatever implements the contract `K` with a value `make` builds on each worker.
    ///
    /// `services.swap_as::<dyn Geocoder>(|| Box::new(FakeGeocoder))`. The
    /// binding that implemented `K` keeps its other types. As with
    /// [`Self::swap`], the fake keeps the replaced contract's handle type.
    #[track_caller]
    pub fn swap_as<K: ?Sized + 'static>(&mut self, make: impl Fn() -> Box<K> + Send + Sync + 'static) -> &mut Self {
        self.push(Descriptor::swap_as(make))
    }

    /// Replaces the binding for `T` with one value shared by every worker.
    ///
    /// Use it for a shared service, an instance, or a config section that a
    /// shared service depends on: `services.swap_shared(StripeConfig::test())`.
    #[track_caller]
    pub fn swap_shared<T: Send + Sync + 'static>(&mut self, value: T) -> &mut Self {
        self.push(Descriptor::swap_shared(value))
    }

    /// Replaces whatever implements the contract `K` with one value shared by every worker.
    ///
    /// `services.swap_shared_as::<dyn Geocoder>(Arc::new(FakeGeocoder))`.
    #[track_caller]
    pub fn swap_shared_as<K: ?Sized + Send + Sync + 'static>(&mut self, value: Arc<K>) -> &mut Self {
        self.push(Descriptor::swap_shared_as(value))
    }

    #[track_caller]
    pub(crate) fn push(&mut self, descriptor: Descriptor) -> &mut Self {
        self.push_at(descriptor, Location::caller())
    }

    pub(crate) fn swap_at<T: 'static>(
        &mut self,
        make: impl Fn() -> T + Send + Sync + 'static,
        location: &'static Location<'static>,
    ) -> &mut Self {
        self.push_at(Descriptor::swap(make), location)
    }

    pub(crate) fn swap_as_at<K: ?Sized + 'static>(
        &mut self,
        make: impl Fn() -> Box<K> + Send + Sync + 'static,
        location: &'static Location<'static>,
    ) -> &mut Self {
        self.push_at(Descriptor::swap_as(make), location)
    }

    pub(crate) fn swap_shared_at<T: Send + Sync + 'static>(
        &mut self,
        value: T,
        location: &'static Location<'static>,
    ) -> &mut Self {
        self.push_at(Descriptor::swap_shared(value), location)
    }

    pub(crate) fn swap_shared_as_at<K: ?Sized + Send + Sync + 'static>(
        &mut self,
        value: Arc<K>,
        location: &'static Location<'static>,
    ) -> &mut Self {
        self.push_at(Descriptor::swap_shared_as(value), location)
    }

    fn push_at(&mut self, descriptor: Descriptor, location: &'static Location<'static>) -> &mut Self {
        self.pending.push(Pending {
            descriptor,
            origin: self.origin,
            location,
        });
        self
    }
}

/// Every live binding and the key each type resolves through.
///
/// It is assembled and checked once per process, then shared by every
/// worker, so it is `Send + Sync`.
pub(crate) struct Table {
    pub(crate) bindings: Vec<Binding>,
    pub(crate) keys: Vec<Key>,
    index: HashMap<TypeId, usize>,
}

pub(crate) struct Binding {
    pub(crate) name: &'static str,
    pub(crate) origin: &'static str,
    pub(crate) location: &'static Location<'static>,
    pub(crate) lifetime: Lifetime,
    pub(crate) lazy: bool,
    pub(crate) request: bool,
    pub(crate) declared: Option<&'static [Requirement]>,
    /// Whether the binding is a test replacement.
    pub(crate) swapped: bool,
    /// The key of each declared dependency, in parameter order.
    pub(crate) dependencies: Box<[usize]>,
    pub(crate) build: Build,
}

pub(crate) struct Key {
    pub(crate) requirement: Requirement,
    pub(crate) binding: usize,
}

impl Table {
    /// Resolves key ownership in registration order, then checks every binding.
    ///
    /// # Errors
    /// Returns every missing dependency, captive dependency, and cycle together.
    pub(crate) fn assemble(mut pending: Vec<Pending>) -> Result<Self, ServiceError> {
        // The latest registration exposing a type owns it. Taking another
        // binding's own type replaces that binding entirely.
        let mut owners: HashMap<TypeId, (usize, Requirement)> = HashMap::new();
        let mut removed = vec![false; pending.len()];
        for index in 0..pending.len() {
            // A per-worker replacement of a binding shared by every worker
            // keeps the `Arc` handles the original was injected through.
            let primary = pending[index].descriptor.keys.primary().type_id();
            let replaces_shared = owners.get(&primary).is_some_and(|&(owner, _)| {
                matches!(
                    pending[owner].descriptor.lifetime,
                    Lifetime::Shared | Lifetime::Instance
                )
            });
            if replaces_shared && let Some(retarget) = pending[index].descriptor.retarget.take() {
                let (keys, build) = retarget();
                pending[index].descriptor.keys = keys;
                pending[index].descriptor.build = build;
            }
            let registration = &pending[index];
            for requirement in registration.descriptor.keys.iter() {
                let Some(&(owner, _)) = owners.get(&requirement.type_id()) else {
                    continue;
                };
                let own = pending[owner].descriptor.keys.primary_group();
                if own.iter().any(|key| key.type_id() == requirement.type_id()) && !removed[owner] {
                    removed[owner] = true;
                    owners.retain(|_, (holder, _)| *holder != owner);
                }
            }
            for requirement in registration.descriptor.keys.iter() {
                owners.insert(requirement.type_id(), (index, requirement));
            }
        }

        let mut renumbered = vec![usize::MAX; pending.len()];
        let mut bindings = Vec::new();
        for (index, registration) in pending.into_iter().enumerate() {
            if removed[index] {
                continue;
            }
            renumbered[index] = bindings.len();
            let Pending {
                descriptor,
                origin,
                location,
            } = registration;
            bindings.push(Binding {
                name: descriptor.name,
                origin,
                location,
                lifetime: descriptor.lifetime,
                lazy: descriptor.lazy,
                request: descriptor.request,
                declared: descriptor.dependencies,
                swapped: descriptor.swapped,
                dependencies: Box::default(),
                build: descriptor.build,
            });
        }

        let mut owned: Vec<_> = owners
            .into_values()
            .filter(|(owner, _)| !removed[*owner])
            .map(|(owner, requirement)| (renumbered[owner], requirement))
            .collect();
        // Keep key numbering deterministic across processes and workers.
        owned.sort_by_key(|(binding, requirement)| (*binding, requirement.type_name()));
        let keys: Vec<Key> = owned
            .into_iter()
            .map(|(binding, requirement)| Key { requirement, binding })
            .collect();
        let index = keys
            .iter()
            .enumerate()
            .map(|(key, entry)| (entry.requirement.type_id(), key))
            .collect();
        let mut table = Self { bindings, keys, index };
        table.check()?;
        Ok(table)
    }

    /// Returns the key a type resolves through.
    #[inline]
    pub(crate) fn key(&self, type_id: TypeId) -> Option<usize> {
        self.index.get(&type_id).copied()
    }

    /// Returns the binding a key resolves through.
    #[inline]
    pub(crate) fn binding_of(&self, key: usize) -> &Binding {
        &self.bindings[self.keys[key].binding]
    }

    fn check(&mut self) -> Result<(), ServiceError> {
        let mut problems = Vec::new();
        let mut resolved = Vec::with_capacity(self.bindings.len());
        for binding in &self.bindings {
            let mut keys = Vec::new();
            for requirement in binding.declared.unwrap_or_default() {
                match self.key(requirement.type_id()) {
                    None => problems.push(ServiceProblem::Missing {
                        binding: describe(binding),
                        dependency: requirement.type_name(),
                    }),
                    Some(key) => {
                        let dependency = self.binding_of(key);
                        if dependency.swapped
                            && binding.lifetime == Lifetime::Shared
                            && dependency.lifetime == Lifetime::Singleton
                        {
                            problems.push(ServiceProblem::Swap {
                                binding: describe(binding),
                                dependency: requirement.type_name(),
                            });
                        } else if !binding.lifetime.may_depend_on(dependency.lifetime) {
                            problems.push(ServiceProblem::Lifetime {
                                binding: describe(binding),
                                lifetime: binding.lifetime,
                                dependency: requirement.type_name(),
                                dependency_lifetime: dependency.lifetime,
                            });
                        }
                        keys.push(key);
                    }
                }
            }
            if binding.request && binding.lifetime != Lifetime::Scoped {
                problems.push(ServiceProblem::Request {
                    binding: describe(binding),
                });
            }
            resolved.push(keys.into_boxed_slice());
        }
        for (binding, keys) in self.bindings.iter_mut().zip(resolved) {
            binding.dependencies = keys;
        }
        problems.extend(self.cycles());
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ServiceError { problems })
        }
    }

    /// Finds each cycle among declared dependencies once.
    fn cycles(&self) -> Vec<ServiceProblem> {
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            New,
            Active,
            Done,
        }

        fn visit(
            table: &Table,
            binding: usize,
            marks: &mut [Mark],
            path: &mut Vec<usize>,
            found: &mut Vec<ServiceProblem>,
        ) {
            marks[binding] = Mark::Active;
            path.push(binding);
            for &key in &table.bindings[binding].dependencies {
                let next = table.keys[key].binding;
                match marks[next] {
                    Mark::New => visit(table, next, marks, path, found),
                    Mark::Active => {
                        let start = path.iter().position(|&entry| entry == next).unwrap_or(0);
                        let mut names: Vec<_> = path[start..].iter().map(|&entry| table.bindings[entry].name).collect();
                        names.push(table.bindings[next].name);
                        found.push(ServiceProblem::Cycle { path: names });
                    }
                    Mark::Done => {}
                }
            }
            path.pop();
            marks[binding] = Mark::Done;
        }

        let mut marks = vec![Mark::New; self.bindings.len()];
        let mut found = Vec::new();
        for binding in 0..self.bindings.len() {
            if marks[binding] == Mark::New {
                visit(self, binding, &mut marks, &mut Vec::new(), &mut found);
            }
        }
        found
    }
}

fn describe(binding: &Binding) -> String {
    format!(
        "`{}` (registered by {} at {})",
        binding.name, binding.origin, binding.location
    )
}

/// Every problem found while checking the registered services.
#[derive(Clone, Debug)]
pub struct ServiceError {
    problems: Vec<ServiceProblem>,
}

impl ServiceError {
    /// Returns each problem.
    #[inline]
    pub fn problems(&self) -> &[ServiceProblem] {
        &self.problems
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.problems.len();
        write!(
            formatter,
            "the services have {count} problem{}:",
            if count == 1 { "" } else { "s" }
        )?;
        for problem in &self.problems {
            write!(formatter, "\n  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ServiceError {}

/// One problem in the registered services.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ServiceProblem {
    /// A factory depends on a type that nothing registers.
    Missing {
        /// The factory and where it was registered.
        binding: String,
        /// The missing type.
        dependency: &'static str,
    },
    /// A factory depends on a service that lives shorter than it does.
    Lifetime {
        /// The factory and where it was registered.
        binding: String,
        /// The factory's lifetime.
        lifetime: Lifetime,
        /// The shorter-lived dependency.
        dependency: &'static str,
        /// The dependency's lifetime.
        dependency_lifetime: Lifetime,
    },
    /// A shared factory depends on a replacement built on each worker.
    Swap {
        /// The factory and where it was registered.
        binding: String,
        /// The replaced type.
        dependency: &'static str,
    },
    /// A factory that isn't scoped takes the request.
    Request {
        /// The factory and where it was registered.
        binding: String,
    },
    /// Factories depend on each other in a loop.
    Cycle {
        /// The factories in the loop, ending where it started.
        path: Vec<&'static str>,
    },
}

impl fmt::Display for ServiceProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { binding, dependency } => {
                write!(formatter, "{binding} needs `{dependency}`, which is not registered")
            }
            Self::Lifetime {
                binding,
                lifetime,
                dependency,
                dependency_lifetime,
            } => write!(
                formatter,
                "{binding} is {lifetime} but needs `{dependency}`, which is {dependency_lifetime}; a service can only depend on services that live at least as long"
            ),
            Self::Swap { binding, dependency } => write!(
                formatter,
                "{binding} is shared (built once per process) but needs `{dependency}`, which was swapped with `swap`, so each worker builds its own; swap it with `swap_shared` or `swap_shared_as` instead"
            ),
            Self::Request { binding } => {
                write!(formatter, "{binding} takes the request, which only scoped services can")
            }
            Self::Cycle { path } => {
                let path: Vec<_> = path.iter().map(|name| format!("`{name}`")).collect();
                write!(
                    formatter,
                    "services depend on each other in a cycle: {}",
                    path.join(" → ")
                )
            }
        }
    }
}
