//! What a registration describes: a binding's keys, lifetime, dependencies, and builder.

use std::{marker::PhantomData, rc::Rc, sync::Arc};

use crate::Error;

use super::{
    Injector, Lifetime, Requirement, Resolver,
    value::{Built, Exposed, Keys, LocalFuture, SharedHolder, SharedValue},
};

/// Builds a worker-owned binding through a generated factory function.
#[doc(hidden)]
pub type LocalBuildFn = for<'a> fn(Injector<'a, 'a>) -> LocalFuture<'a, Result<Built, Error>>;

/// Builds a shared binding through a generated factory function.
#[doc(hidden)]
pub type SharedBuildFn = for<'a> fn(Injector<'a, 'a>) -> LocalFuture<'a, Result<Arc<dyn SharedValue>, Error>>;

/// A registered binding before the table is assembled.
///
/// Generated factories create it through [`super::Factory::descriptor`].
#[doc(hidden)]
pub struct Descriptor {
    pub(crate) name: &'static str,
    pub(crate) lifetime: Lifetime,
    pub(crate) lazy: bool,
    pub(crate) keys: Keys,
    /// The dependencies in parameter order, or `None` when a closure
    /// discovers them while it runs.
    pub(crate) dependencies: Option<&'static [Requirement]>,
    /// Whether the factory takes the request, which only scoped factories may.
    pub(crate) request: bool,
    pub(crate) build: Build,
    /// Whether this registration is a test replacement.
    pub(crate) swapped: bool,
    /// For a per-worker replacement: how to expose it through `Arc` handles
    /// instead, when the binding it replaces was shared by every worker.
    pub(crate) retarget: Option<Retarget>,
}

/// Rebuilds a per-worker replacement's keys and builder around `Arc` handles.
pub(crate) type Retarget = Box<dyn FnOnce() -> (Keys, Build) + Send + Sync>;

/// How a binding's value comes to exist.
pub(crate) enum Build {
    /// Already built once per process: an instance or a config section.
    Ready(Arc<dyn SharedValue>),
    /// Built once per process.
    Shared(Arc<dyn SharedBuilder>),
    /// Built once per worker, or once per unit of work.
    Local(Arc<dyn LocalBuilder>),
}

pub(crate) trait LocalBuilder: Send + Sync {
    fn build<'a>(&'a self, injector: Injector<'a, 'a>) -> LocalFuture<'a, Result<Built, Error>>;
}

pub(crate) trait SharedBuilder: Send + Sync {
    fn build<'a>(&'a self, injector: Injector<'a, 'a>) -> LocalFuture<'a, Result<Arc<dyn SharedValue>, Error>>;
}

impl LocalBuilder for LocalBuildFn {
    #[inline]
    fn build<'a>(&'a self, injector: Injector<'a, 'a>) -> LocalFuture<'a, Result<Built, Error>> {
        self(injector)
    }
}

impl SharedBuilder for SharedBuildFn {
    #[inline]
    fn build<'a>(&'a self, injector: Injector<'a, 'a>) -> LocalFuture<'a, Result<Arc<dyn SharedValue>, Error>> {
        self(injector)
    }
}

impl Descriptor {
    /// Describes a generated per-core factory.
    pub fn singleton(
        name: &'static str,
        keys: Keys,
        dependencies: &'static [Requirement],
        lazy: bool,
        build: LocalBuildFn,
    ) -> Self {
        Self {
            name,
            lifetime: Lifetime::Singleton,
            lazy,
            keys,
            dependencies: Some(dependencies),
            request: false,
            build: Build::Local(Arc::new(build)),
            swapped: false,
            retarget: None,
        }
    }

    /// Describes a generated per-unit-of-work factory.
    pub fn scoped(
        name: &'static str,
        keys: Keys,
        dependencies: &'static [Requirement],
        request: bool,
        build: LocalBuildFn,
    ) -> Self {
        Self {
            name,
            lifetime: Lifetime::Scoped,
            lazy: false,
            keys,
            dependencies: Some(dependencies),
            request,
            build: Build::Local(Arc::new(build)),
            swapped: false,
            retarget: None,
        }
    }

    /// Describes a generated per-process factory.
    pub fn shared(name: &'static str, keys: Keys, dependencies: &'static [Requirement], build: SharedBuildFn) -> Self {
        Self {
            name,
            lifetime: Lifetime::Shared,
            lazy: false,
            keys,
            dependencies: Some(dependencies),
            request: false,
            build: Build::Shared(Arc::new(build)),
            swapped: false,
            retarget: None,
        }
    }

    /// Describes an already-built value shared by every worker.
    pub(crate) fn instance<T: Send + Sync + 'static>(name: &'static str, value: Arc<T>) -> Self {
        Self {
            name,
            lifetime: Lifetime::Instance,
            lazy: false,
            keys: Keys::shared::<T>(),
            dependencies: Some(&[]),
            request: false,
            build: Build::Ready(SharedHolder::plain(value)),
            swapped: false,
            retarget: None,
        }
    }

    /// Describes a closure-built binding whose dependencies are discovered when it runs.
    pub(crate) fn closure<T: 'static, F>(name: &'static str, lifetime: Lifetime, build: F) -> Self
    where
        F: for<'r> AsyncFn(&'r Resolver<'r>) -> Result<T, Error> + Send + Sync + 'static,
    {
        Self {
            name,
            lifetime,
            lazy: false,
            keys: Keys::local::<T>(),
            dependencies: None,
            request: false,
            build: Build::Local(Arc::new(Closure {
                build,
                output: PhantomData::<fn() -> T>,
            })),
            swapped: false,
            retarget: None,
        }
    }

    /// Describes a closure-built binding shared by every worker.
    pub(crate) fn shared_closure<T: Send + Sync + 'static, F>(name: &'static str, build: F) -> Self
    where
        F: for<'r> AsyncFn(&'r Resolver<'r>) -> Result<T, Error> + Send + Sync + 'static,
    {
        Self {
            name,
            lifetime: Lifetime::Shared,
            lazy: false,
            keys: Keys::shared::<T>(),
            dependencies: None,
            request: false,
            build: Build::Shared(Arc::new(SharedClosure {
                build,
                output: PhantomData::<fn() -> T>,
            })),
            swapped: false,
            retarget: None,
        }
    }

    /// Describes a replacement for `T`, built on each worker by calling `make`.
    ///
    /// It is exposed through `Rc<T>`, or through `Arc<T>` when the binding it
    /// replaces was shared by every worker, so `#[dependency(clone)]`
    /// parameters keep resolving.
    pub(crate) fn swap<T: 'static>(make: impl Fn() -> T + Send + Sync + 'static) -> Self {
        let make = Arc::new(make);
        let shared = Arc::clone(&make);
        Self {
            name: std::any::type_name::<T>(),
            lifetime: Lifetime::Singleton,
            lazy: false,
            keys: Keys::local::<T>(),
            dependencies: Some(&[]),
            request: false,
            build: Build::Local(Arc::new(Swap(move || {
                Built::local(Rc::new(make()), |_, exposed| exposed, None)
            }))),
            swapped: true,
            retarget: Some(Box::new(move || {
                let build = Build::Local(Arc::new(Swap(move || {
                    Built::exposed(Exposed::shared(Arc::new(shared())))
                })));
                (Keys::shared::<T>(), build)
            })),
        }
    }

    /// Describes a replacement for the contract `K`, built on each worker by calling `make`.
    ///
    /// It is exposed through `Rc<K>`, or through `Arc<K>` when the binding
    /// that implemented `K` was shared by every worker.
    pub(crate) fn swap_as<K: ?Sized + 'static>(make: impl Fn() -> Box<K> + Send + Sync + 'static) -> Self {
        let make = Arc::new(make);
        let shared = Arc::clone(&make);
        Self {
            name: std::any::type_name::<K>(),
            lifetime: Lifetime::Singleton,
            lazy: false,
            keys: Keys::contract::<K>(),
            dependencies: Some(&[]),
            request: false,
            build: Build::Local(Arc::new(Swap(move || {
                Built::exposed(Exposed::default().local_contract::<K>(Rc::from(make())))
            }))),
            swapped: true,
            retarget: Some(Box::new(move || {
                let build = Build::Local(Arc::new(Swap(move || {
                    Built::exposed(Exposed::default().shared_contract::<K>(Arc::from(shared())))
                })));
                (Keys::shared_contract_only::<K>(), build)
            })),
        }
    }

    /// Describes a replacement for `T` shared by every worker, which shared services may depend on.
    pub(crate) fn swap_shared<T: Send + Sync + 'static>(value: T) -> Self {
        Self {
            swapped: true,
            ..Self::instance(std::any::type_name::<T>(), Arc::new(value))
        }
    }

    /// Describes a replacement for the contract `K` shared by every worker.
    pub(crate) fn swap_shared_as<K: ?Sized + Send + Sync + 'static>(value: Arc<K>) -> Self {
        Self {
            name: std::any::type_name::<K>(),
            lifetime: Lifetime::Instance,
            lazy: false,
            keys: Keys::shared_contract_only::<K>(),
            dependencies: Some(&[]),
            request: false,
            build: Build::Ready(Arc::new(SharedContract(value))),
            swapped: true,
            retarget: None,
        }
    }
}

/// A contract replacement shared by every worker.
struct SharedContract<K: ?Sized + Send + Sync + 'static>(Arc<K>);

impl<K: ?Sized + Send + Sync + 'static> SharedValue for SharedContract<K> {
    fn expose(&self) -> Exposed {
        Exposed::default().shared_contract::<K>(Arc::clone(&self.0))
    }

    fn shutdown(&self) -> Option<LocalFuture<'_, ()>> {
        None
    }
}

/// A closure registered with `singleton_with` or `scoped_with`.
struct Closure<F, T> {
    build: F,
    output: PhantomData<fn() -> T>,
}

impl<F, T> LocalBuilder for Closure<F, T>
where
    F: for<'r> AsyncFn(&'r Resolver<'r>) -> Result<T, Error> + Send + Sync,
    T: 'static,
{
    fn build<'a>(&'a self, injector: Injector<'a, 'a>) -> LocalFuture<'a, Result<Built, Error>> {
        Box::pin(async move {
            let resolver = injector.into_resolver();
            let value = (self.build)(&resolver).await?;
            Ok(Built::local(Rc::new(value), |_, exposed| exposed, None))
        })
    }
}

/// A closure registered with `shared_with`.
struct SharedClosure<F, T> {
    build: F,
    output: PhantomData<fn() -> T>,
}

impl<F, T> SharedBuilder for SharedClosure<F, T>
where
    F: for<'r> AsyncFn(&'r Resolver<'r>) -> Result<T, Error> + Send + Sync,
    T: Send + Sync + 'static,
{
    fn build<'a>(&'a self, injector: Injector<'a, 'a>) -> LocalFuture<'a, Result<Arc<dyn SharedValue>, Error>> {
        Box::pin(async move {
            let resolver = injector.into_resolver();
            let value = (self.build)(&resolver).await?;
            Ok(SharedHolder::share(value, |_, exposed| exposed, None))
        })
    }
}

/// A replacement registered with `swap` or `swap_as`.
struct Swap<F>(F);

impl<F: Fn() -> Built + Send + Sync> LocalBuilder for Swap<F> {
    fn build<'a>(&'a self, _: Injector<'a, 'a>) -> LocalFuture<'a, Result<Built, Error>> {
        Box::pin(async move { Ok((self.0)()) })
    }
}
