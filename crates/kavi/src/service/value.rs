//! How built services are stored and handed out.
//!
//! A binding exposes one or more keys: its own type, an `Rc` or `Arc` handle
//! to it for `#[dependency(clone)]`, and each trait contract with its handle.
//! Every exposure is stored as an `Rc<dyn Any>` holding a [`Value`] of the
//! key's type, so a lookup is a `TypeId` comparison and a downcast.

use std::{
    any::{Any, TypeId},
    fmt,
    future::Future,
    ops::Deref,
    pin::Pin,
    rc::Rc,
    sync::Arc,
};

use super::Requirement;

/// A future borrowed from the worker, without `Send`.
pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// One exposed key's value: owned by this worker, or shared by every worker.
pub(crate) enum Value<K: ?Sized + 'static> {
    Local(Rc<K>),
    Shared(Arc<K>),
}

impl<K: ?Sized + 'static> Deref for Value<K> {
    type Target = K;

    #[inline]
    fn deref(&self) -> &K {
        match self {
            Self::Local(value) => value,
            Self::Shared(value) => value,
        }
    }
}

fn erase<K: ?Sized + 'static>(value: Value<K>) -> Rc<dyn Any> {
    Rc::new(value)
}

/// The keys a binding exposes, in the order its [`Exposed`] values are produced.
///
/// The first key is the binding's own type. Generated factories build both
/// lists from the same contract list, so they always agree.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct Keys(Vec<Requirement>);

impl Keys {
    /// Exposes `T` and `Rc<T>` for a value owned by each worker.
    pub fn local<T: 'static>() -> Self {
        Self(vec![Requirement::of::<T>(), Requirement::of::<Rc<T>>()])
    }

    /// Exposes `T` and `Arc<T>` for a value shared by every worker, or a
    /// worker's replacement of one.
    pub fn shared<T: 'static>() -> Self {
        Self(vec![Requirement::of::<T>(), Requirement::of::<Arc<T>>()])
    }

    /// Adds the contract `K` and `Rc<K>`.
    #[must_use]
    pub fn local_contract<K: ?Sized + 'static>(mut self) -> Self {
        self.0.extend([Requirement::of::<K>(), Requirement::of::<Rc<K>>()]);
        self
    }

    /// Adds the contract `K` and `Arc<K>`.
    #[must_use]
    pub fn shared_contract<K: ?Sized + 'static>(mut self) -> Self {
        self.0.extend([Requirement::of::<K>(), Requirement::of::<Arc<K>>()]);
        self
    }

    /// Exposes only the contract `K` and `Rc<K>`, for a replacement of that contract.
    pub(crate) fn contract<K: ?Sized + 'static>() -> Self {
        Self(vec![Requirement::of::<K>(), Requirement::of::<Rc<K>>()])
    }

    /// Exposes only the contract `K` and `Arc<K>`, for a replacement of a shared contract.
    pub(crate) fn shared_contract_only<K: ?Sized + 'static>() -> Self {
        Self(vec![Requirement::of::<K>(), Requirement::of::<Arc<K>>()])
    }

    /// Returns the binding's own type.
    pub(crate) fn primary(&self) -> Requirement {
        self.0[0]
    }

    /// Returns the keys that belong to the binding's own type: it and its handle.
    pub(crate) fn primary_group(&self) -> &[Requirement] {
        &self.0[..2]
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = Requirement> + '_ {
        self.0.iter().copied()
    }
}

/// A built binding's exposed values, one for each of its keys.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct Exposed {
    values: Vec<(TypeId, Rc<dyn Any>)>,
}

impl Exposed {
    /// Exposes `value` as `T` and `Rc<T>`.
    pub fn local<T: 'static>(value: Rc<T>) -> Self {
        Self {
            values: vec![
                (TypeId::of::<T>(), erase(Value::Local(Rc::clone(&value)))),
                (TypeId::of::<Rc<T>>(), erase(Value::Local(Rc::new(value)))),
            ],
        }
    }

    /// Exposes `value` as `T` and `Arc<T>`.
    pub fn shared<T: 'static>(value: Arc<T>) -> Self {
        Self {
            values: vec![
                (TypeId::of::<T>(), erase(Value::Shared(Arc::clone(&value)))),
                (TypeId::of::<Arc<T>>(), erase(Value::Local(Rc::new(value)))),
            ],
        }
    }

    /// Also exposes `value` as the contract `K` and `Rc<K>`.
    ///
    /// Pass the binding's `Rc<T>`; it coerces to `Rc<K>` at the call.
    #[must_use]
    pub fn local_contract<K: ?Sized + 'static>(mut self, value: Rc<K>) -> Self {
        self.values.extend([
            (TypeId::of::<K>(), erase(Value::Local(Rc::clone(&value)))),
            (TypeId::of::<Rc<K>>(), erase(Value::Local(Rc::new(value)))),
        ]);
        self
    }

    /// Also exposes `value` as the contract `K` and `Arc<K>`.
    ///
    /// Pass the binding's `Arc<T>`; it coerces to `Arc<K>` at the call.
    #[must_use]
    pub fn shared_contract<K: ?Sized + 'static>(mut self, value: Arc<K>) -> Self {
        self.values.extend([
            (TypeId::of::<K>(), erase(Value::Shared(Arc::clone(&value)))),
            (TypeId::of::<Arc<K>>(), erase(Value::Local(Rc::new(value)))),
        ]);
        self
    }

    pub(crate) fn get(&self, key: TypeId) -> Option<&Rc<dyn Any>> {
        self.values
            .iter()
            .find_map(|(type_id, value)| (*type_id == key).then_some(value))
    }
}

/// Adds a binding's trait contracts to its exposures.
#[doc(hidden)]
pub type LocalContracts<T> = fn(&Rc<T>, Exposed) -> Exposed;

/// Adds a shared service's trait contracts to its exposures.
#[doc(hidden)]
pub type SharedContracts<T> = fn(&Arc<T>, Exposed) -> Exposed;

/// Calls a service's [`super::Shutdown`] implementation.
#[doc(hidden)]
pub type ShutdownFn<T> = for<'a> fn(&'a T) -> LocalFuture<'a, ()>;

/// Shuts a service down through its [`super::Shutdown`] implementation.
#[doc(hidden)]
pub fn shutdown<T: super::Shutdown>(value: &T) -> LocalFuture<'_, ()> {
    Box::pin(value.shutdown())
}

/// A shutdown that owns its service, run when the worker shuts down.
pub(crate) type LocalShutdown = Box<dyn FnOnce() -> LocalFuture<'static, ()>>;

/// A worker-owned service, built once per worker or once per unit of work.
#[doc(hidden)]
pub struct Built {
    pub(crate) exposed: Exposed,
    pub(crate) shutdown: Option<LocalShutdown>,
}

impl Built {
    /// Exposes a built value, its contracts, and its shutdown.
    pub fn local<T: 'static>(value: Rc<T>, contracts: LocalContracts<T>, shutdown: Option<ShutdownFn<T>>) -> Self {
        let exposed = contracts(&value, Exposed::local(Rc::clone(&value)));
        let shutdown = shutdown
            .map(|shutdown| -> LocalShutdown { Box::new(move || Box::pin(async move { shutdown(&value).await })) });
        Self { exposed, shutdown }
    }

    /// Exposes a built value under exactly the given exposures, without a shutdown.
    pub(crate) fn exposed(exposed: Exposed) -> Self {
        Self {
            exposed,
            shutdown: None,
        }
    }
}

/// A service built once per process and shared by every worker.
///
/// Each worker asks it for its own exposures, so contracts are coerced on the
/// worker and need not be `Send`.
#[doc(hidden)]
pub trait SharedValue: Send + Sync + 'static {
    /// Builds this worker's exposures of the shared value.
    fn expose(&self) -> Exposed;

    /// Shuts the value down, when it was registered with a shutdown.
    fn shutdown(&self) -> Option<LocalFuture<'_, ()>>;
}

/// A shared value with its contracts and shutdown.
#[doc(hidden)]
pub struct SharedHolder<T: Send + Sync + 'static> {
    value: Arc<T>,
    contracts: SharedContracts<T>,
    shutdown: Option<ShutdownFn<T>>,
}

impl<T: Send + Sync + 'static> SharedHolder<T> {
    /// Holds a shared value and erases its type.
    pub fn share(value: T, contracts: SharedContracts<T>, shutdown: Option<ShutdownFn<T>>) -> Arc<dyn SharedValue> {
        Arc::new(Self {
            value: Arc::new(value),
            contracts,
            shutdown,
        })
    }

    /// Holds a value without contracts or shutdown, such as an instance or a config section.
    pub(crate) fn plain(value: Arc<T>) -> Arc<dyn SharedValue> {
        Arc::new(Self {
            value,
            contracts: |_, exposed| exposed,
            shutdown: None,
        })
    }
}

impl<T: Send + Sync + 'static> SharedValue for SharedHolder<T> {
    fn expose(&self) -> Exposed {
        (self.contracts)(&self.value, Exposed::shared(Arc::clone(&self.value)))
    }

    fn shutdown(&self) -> Option<LocalFuture<'_, ()>> {
        self.shutdown.map(|shutdown| shutdown(&self.value))
    }
}

/// A resolved service, borrowed from the worker's registry or owned for a unit of work.
///
/// It dereferences to `T`. Worker services, shared services, instances, and config
/// sections are borrowed for the life of the registry; scoped services are
/// held through an `Rc`, because they belong to their context.
pub enum Resolved<'s, T: ?Sized + 'static> {
    /// A value borrowed from the worker's registry.
    Borrowed(&'s T),
    /// A value held for its unit of work.
    Owned(ServiceRef<T>),
}

impl<T: ?Sized + 'static> Deref for Resolved<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value,
        }
    }
}

impl<T: ?Sized + fmt::Debug + 'static> fmt::Debug for Resolved<'_, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        T::fmt(self, formatter)
    }
}

/// An owned handle to a resolved service.
///
/// Returned by [`crate::service()`]. It dereferences to `T` and keeps the
/// service alive while it is held. Cloning it is cheap.
pub struct ServiceRef<T: ?Sized + 'static>(Rc<Value<T>>);

impl<T: ?Sized + 'static> ServiceRef<T> {
    /// Wraps a value shared by every worker, such as a loaded config section.
    pub(crate) fn shared(value: Arc<T>) -> Self {
        Self(Rc::new(Value::Shared(value)))
    }

    /// Recovers a typed handle from an exposure of key `T`.
    pub(crate) fn from_exposure(value: &Rc<dyn Any>) -> Option<Self> {
        Rc::clone(value).downcast::<Value<T>>().ok().map(Self)
    }
}

impl<T: ?Sized + 'static> Clone for ServiceRef<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T: ?Sized + 'static> Deref for ServiceRef<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized + fmt::Debug + 'static> fmt::Debug for ServiceRef<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        T::fmt(self, formatter)
    }
}

/// Borrows the value of key `T` from an exposure.
pub(crate) fn borrow<T: ?Sized + 'static>(value: &Rc<dyn Any>) -> Option<&T> {
    value.downcast_ref::<Value<T>>().map(|value| &**value)
}
