//! The worker-local service registry.
//!
//! Each worker owns one [`Services`] registry, built at startup and fixed
//! after boot. Controllers, middleware, and factories declare the services
//! they need as typed parameters; the application checks every declaration
//! against the registered services before it serves anything, then resolves
//! each one through a precomputed key.
//!
//! Declare a factory with an attribute that names its lifetime:
//!
//! ```rust
//! use kavi::{Error, config::Section};
//!
//! #[derive(Section)]
//! pub struct StripeConfig {
//!     #[env("STRIPE_KEY")]
//!     pub key: String,
//! }
//!
//! pub struct HttpClient;
//! pub struct Stripe { key: String }
//! pub struct RateLimiter;
//!
//! #[kavi::service::worker]
//! async fn http_client() -> Result<HttpClient, Error> {
//!     Ok(HttpClient)
//! }
//!
//! #[kavi::service::worker]
//! async fn stripe(config: &StripeConfig, _http: &HttpClient) -> Result<Stripe, Error> {
//!     Ok(Stripe { key: config.key.clone() })
//! }
//!
//! #[kavi::service::shared]
//! async fn rate_limiter() -> Result<RateLimiter, Error> {
//!     Ok(RateLimiter)
//! }
//! ```
//!
//! | Attribute | Built | Can depend on |
//! | --- | --- | --- |
//! | `#[kavi::service::shared]` | Once per process, before the workers start. The value must be `Send + Sync`. | Config sections, instances, other shared services |
//! | `#[kavi::service::worker]` | Once per worker, eagerly at startup | The above and other worker services |
//! | `#[kavi::service::scoped]` | Once per unit of work, on first use. May take `&Request` first. | All of the above and other scoped services |
//!
//! A shared service is what other frameworks call a singleton: one value for
//! the whole process, which every worker uses. Use it for state that must
//! agree across the process, such as a rate limiter, or for large data that
//! shouldn't be copied per worker. A worker service is built on each worker
//! and needs neither `Send` nor locks: use it for connection pools, clients,
//! and caches local to the worker.
//!
//! Register factories with [`Registrar::add`], already-built values with
//! [`Registrar::instance`], and fakes with [`Registrar::swap`], or with
//! [`Registrar::swap_shared`] for a fake that shared services depend on.
//!
//! A worker service outlives every request, so its factory never runs in
//! one: whether it is built at startup or, when lazy, on first use, it runs
//! in a [`crate::context::Context`] of its own without request information.
//! Ambient lookups it makes, such as [`crate::service()`], are checked as its
//! own dependencies are. Scoped factories run in their unit of work's
//! context, and shared factories, which run before any worker exists,
//! run without one.
//!
//! Factory options go in the attribute's parentheses:
//!
//! - `lazy` builds a worker service on first use instead of at startup. A
//!   failure goes to the error pipeline, and the next use tries again.
//! - `shutdown` calls the service's [`Shutdown`] implementation when its
//!   worker, or for a shared service the process, shuts down, newest first.
//! - `as = dyn Trait` also registers the service as that trait contract.
//!   Repeat it for several contracts.
//! - `crate = "framework_alias"` supports a renamed Kavi crate.
//!
//! Each service can also be injected as an owned handle with
//! `#[dependency(clone)]`: `Rc<T>` for worker and scoped services, and
//! `Arc<T>` for shared services, instances, and config sections.

mod descriptor;
mod provider;
mod registry;
mod table;
mod value;

use std::{
    any::{TypeId, type_name},
    fmt,
};

pub use descriptor::Descriptor;
pub use kavi_macros::{Provider, scoped, shared, worker};
pub use provider::Provider;
pub use registry::{Dependencies, Injector, Resolver, Services};
pub use table::{Registrar, ServiceError, ServiceProblem};
pub use value::{Resolved, ServiceRef};

pub(crate) use provider::ErasedProvider;
pub(crate) use registry::{Frame, ScopedCell};
pub(crate) use table::{Pending, Table};
pub(crate) use value::SharedValue;

/// How long a service lives, and so what it may depend on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lifetime {
    /// An already-built value registered with [`Registrar::instance`], or a config section.
    Instance,
    /// Built once per process and shared by every worker.
    Shared,
    /// Built once per worker.
    Worker,
    /// Built once per unit of work.
    Scoped,
}

impl Lifetime {
    /// Returns whether a service with this lifetime may depend on one with `other`.
    ///
    /// A service may only depend on services that live at least as long, so
    /// it never holds on to one that has been dropped.
    #[inline]
    pub fn may_depend_on(self, other: Self) -> bool {
        match self {
            Self::Instance => false,
            Self::Shared => matches!(other, Self::Instance | Self::Shared),
            Self::Worker => !matches!(other, Self::Scoped),
            Self::Scoped => true,
        }
    }
}

impl fmt::Display for Lifetime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Instance => "an instance",
            Self::Shared => "shared (built once per process)",
            Self::Worker => "a worker service (built once per worker)",
            Self::Scoped => "scoped (built once per unit of work)",
        })
    }
}

/// A service type that a handler or factory needs.
///
/// Generated handlers and factories list their requirements as constants,
/// so the application can check them before it serves anything.
#[derive(Clone, Copy)]
pub struct Requirement {
    type_id: TypeId,
    type_name: fn() -> &'static str,
}

impl Requirement {
    /// Describes a requirement for `T`.
    #[inline]
    pub const fn of<T: ?Sized + 'static>() -> Self {
        Self {
            type_id: TypeId::of::<T>(),
            type_name: type_name::<T>,
        }
    }

    /// Returns the required type's identifier.
    #[inline]
    pub fn type_id(&self) -> TypeId {
        self.type_id
    }

    /// Returns the required type's name.
    #[inline]
    pub fn type_name(&self) -> &'static str {
        (self.type_name)()
    }
}

impl fmt::Debug for Requirement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Requirement").field(&self.type_name()).finish()
    }
}

impl PartialEq for Requirement {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.type_id == other.type_id
    }
}

impl Eq for Requirement {}

/// Releases a service's resources when its worker or the process shuts down.
///
/// Opt in per factory with `#[kavi::service::worker(shutdown)]` or
/// `#[kavi::service::shared(shutdown)]`. Shutdowns run newest first, after serving has
/// stopped, so a service shuts down before the services it depends on.
#[allow(async_fn_in_trait)]
pub trait Shutdown {
    /// Releases the service's resources.
    async fn shutdown(&self);
}

/// A registrable service factory.
///
/// Implemented by the factories `#[kavi::service::shared]`, `#[kavi::service::worker]`, and
/// `#[kavi::service::scoped]` generate. Register one with [`Registrar::add`].
pub trait Factory: 'static {
    /// The service the factory builds.
    type Service: ?Sized + 'static;

    /// Describes the binding this factory registers.
    #[doc(hidden)]
    fn descriptor(self) -> Descriptor;
}

/// Items used by generated factories and handlers, exported as
/// `kavi::__private::service`.
pub(crate) mod generated {
    pub use super::{
        descriptor::{LocalBuildFn, SharedBuildFn},
        value::{
            Built, Exposed, Keys, LocalContracts, LocalFuture, SharedContracts, SharedHolder, SharedValue, ShutdownFn,
            shutdown,
        },
    };

    /// Converts a factory's return value into its service, propagating a failure.
    pub trait IntoService<T> {
        /// Returns the service, or the failure as an [`crate::Error`].
        ///
        /// # Errors
        /// Returns the factory's failure.
        fn into_service(self) -> Result<T, crate::Error>;
    }

    impl<T, E: Into<crate::Error>> IntoService<T> for Result<T, E> {
        #[inline]
        fn into_service(self) -> Result<T, crate::Error> {
            self.map_err(Into::into)
        }
    }

    /// Wraps a factory's plain return value.
    pub struct Infallible<T>(pub T);

    impl<T> IntoService<T> for Infallible<T> {
        #[inline]
        fn into_service(self) -> Result<T, crate::Error> {
            Ok(self.0)
        }
    }
}
