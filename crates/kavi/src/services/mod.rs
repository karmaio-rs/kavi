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
//! use std::time::Duration;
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
//!
//! #[kavi::singleton]
//! async fn http_client() -> Result<HttpClient, Error> {
//!     Ok(HttpClient)
//! }
//!
//! #[kavi::singleton]
//! async fn stripe(config: &StripeConfig, _http: &HttpClient) -> Result<Stripe, Error> {
//!     Ok(Stripe { key: config.key.clone() })
//! }
//! ```
//!
//! | Attribute | Built | Can depend on |
//! | --- | --- | --- |
//! | `#[kavi::shared]` | Once per process, before the workers start. The value must be `Send + Sync`. | Config sections, instances, other shared services |
//! | `#[kavi::singleton]` | Once per worker, eagerly at startup | The above and other singletons |
//! | `#[kavi::scoped]` | Once per unit of work, on first use. May take `&Request` first. | All of the above and other scoped services |
//!
//! Register factories with [`Registrar::add`], already-built values with
//! [`Registrar::instance`], and fakes with [`Registrar::swap`].
//!
//! Factory options go in the attribute's parentheses:
//!
//! - `lazy` builds a singleton on first use instead of at startup. A failure
//!   goes to the error pipeline, and the next use tries again.
//! - `shutdown` calls the service's [`Shutdown`] implementation when its
//!   worker, or for a shared service the process, shuts down, newest first.
//! - `as = dyn Trait` also registers the service as that trait contract.
//!   Repeat it for several contracts.
//! - `crate = "framework_alias"` supports a renamed Kavi crate.
//!
//! Each service can also be injected as an owned handle with
//! `#[dependency(clone)]`: `Rc<T>` for singletons and scoped services, and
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

use crate::{Error, context};

pub use descriptor::Descriptor;
pub use kavi_macros::{scoped, shared, singleton};
pub use provider::Provider;
pub use registry::{Dependencies, Injector, Resolver, Services};
pub use table::{Registrar, ServiceError, ServiceProblem};
pub use value::{Resolved, ServiceRef};

pub(crate) use provider::ErasedProvider;
pub(crate) use registry::ScopedCell;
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
    Singleton,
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
            Self::Singleton => !matches!(other, Self::Scoped),
            Self::Scoped => true,
        }
    }
}

impl fmt::Display for Lifetime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Instance => "an instance",
            Self::Shared => "shared (built once per process)",
            Self::Singleton => "a singleton (built once per worker)",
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
/// Opt in per factory with `#[kavi::singleton(shutdown)]` or
/// `#[kavi::shared(shutdown)]`. Shutdowns run newest first, after serving has
/// stopped, so a service shuts down before the services it depends on.
#[allow(async_fn_in_trait)]
pub trait Shutdown {
    /// Releases the service's resources.
    async fn shutdown(&self);
}

/// Resolves a registered service through the current unit of work.
///
/// This is the unchecked escape hatch: a controller or factory that declares
/// `&T` as a parameter is checked when the application is built, but this
/// lookup is only checked when it runs. Use it where a parameter can't reach,
/// such as inside an extractor or a model method. Scoped services resolve to
/// the current unit of work's instance.
///
/// ```rust
/// # use kavi::Error;
/// # struct Mailer;
/// # impl Mailer { async fn send(&self) {} }
/// async fn welcome() -> Result<(), Error> {
///     let mailer = kavi::service::<Mailer>().await?;
///     mailer.send().await;
///     Ok(())
/// }
/// ```
///
/// # Errors
/// Returns an error outside every unit of work, when nothing registers `T`,
/// or when building `T` fails.
pub async fn service<T: ?Sized + 'static>() -> Result<ServiceRef<T>, Error> {
    let context = context::current()?;
    context.app().services.owned::<T>().await
}

/// A registrable service factory.
///
/// Implemented by the factories `#[kavi::singleton]`, `#[kavi::scoped]`, and
/// `#[kavi::shared]` generate. Register one with [`Registrar::add`].
pub trait Factory: 'static {
    /// The service the factory builds.
    type Service: ?Sized + 'static;

    /// Describes the binding this factory registers.
    #[doc(hidden)]
    fn descriptor(self) -> Descriptor;
}

/// Items used by generated factories and handlers.
#[doc(hidden)]
pub mod __private {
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
