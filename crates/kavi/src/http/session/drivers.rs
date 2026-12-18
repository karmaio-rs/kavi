//! Choosing the session driver: the built-in ones and those packages register.

use std::rc::Rc;

use super::{
    SessionConfig, SessionDriver,
    store::{ErasedStore, FileStore, MemoryStore, SessionStore},
};
use crate::{
    Error,
    config::AppConfig,
    crypt::Encrypter,
    service::{Factory, Registrar},
};

/// Where the configured driver keeps sessions, and the encrypter for their data.
///
/// Each worker builds it when the application starts.
pub(crate) struct SessionBackend {
    pub(crate) kind: BackendKind,
    /// The cookie driver's encrypter, or a store's when `SESSION_ENCRYPT` is on.
    pub(crate) encrypter: Option<Encrypter>,
}

pub(crate) enum BackendKind {
    /// The session lives in its encrypted cookie.
    Cookie,
    /// The session lives in a store, and its cookie holds the ID.
    Store(Rc<dyn ErasedStore>),
}

impl SessionBackend {
    fn new(kind: BackendKind, session: &SessionConfig, app: &AppConfig) -> Result<Self, Error> {
        let needs_key = matches!(kind, BackendKind::Cookie) || session.encrypt;
        let encrypter = if needs_key {
            let encrypter = Encrypter::from_config(app).map_err(|error| {
                let reason = match kind {
                    BackendKind::Cookie => "the `cookie` session driver encrypts the session",
                    BackendKind::Store(_) => "`SESSION_ENCRYPT` encrypts the session",
                };
                Error::internal(error).context(format!("{reason}, so it needs `APP_KEY`"))
            })?;
            Some(encrypter)
        } else {
            None
        };
        Ok(Self { kind, encrypter })
    }
}

/// Registers session drivers, selected by `SESSION_DRIVER`.
///
/// Obtain it with [`Registrar::sessions`] in a provider's `register`. Only the
/// selected driver's factory is registered, and its store is built when the
/// application starts, so a failing factory stops startup. A later
/// registration under the same name replaces an earlier one, including a
/// built-in driver.
///
/// ```rust
/// use jiff::SignedDuration;
/// use kavi::{Error, http::session::{Identity, SessionStore, Write}, service::Registrar};
///
/// pub struct MemcachedStore;
///
/// impl SessionStore for MemcachedStore {
///     async fn read(&self, _id: &str, _lifetime: SignedDuration) -> Result<Option<String>, Error> {
///         # Ok(None)
///         // ...
///     }
///     # async fn write(&self, _: &str, _: String, _: SignedDuration, _: &Identity, _: Write) -> Result<(), Error> { Ok(()) }
///     # async fn destroy(&self, _: &str) -> Result<(), Error> { Ok(()) }
///     // `write` and `destroy`...
/// }
///
/// #[kavi::service::singleton]
/// async fn memcached_store() -> Result<MemcachedStore, Error> {
///     Ok(MemcachedStore)
/// }
///
/// fn register(services: &mut Registrar<'_>) {
///     services.sessions().extend("memcached", memcached_store());
/// }
/// ```
pub struct SessionDrivers<'r, 'a> {
    services: &'r mut Registrar<'a>,
}

impl SessionDrivers<'_, '_> {
    /// Registers `factory`'s store as the driver `name`, case-insensitively.
    ///
    /// `factory` is a `#[kavi::service::singleton]` or `#[kavi::service::shared]` factory whose
    /// service implements [`SessionStore`]. It is registered only when
    /// `SESSION_DRIVER` names this driver.
    #[track_caller]
    pub fn extend<F>(&mut self, name: &str, factory: F) -> &mut Self
    where
        F: Factory,
        F::Service: SessionStore + Sized,
    {
        if !self.is_selected(name) {
            return self;
        }
        self.services.add(factory);
        self.services.singleton_with::<SessionBackend>(async |resolver| {
            let store = resolver.owned::<F::Service>().await?;
            let (session, app) = configs(resolver.config())?;
            SessionBackend::new(BackendKind::Store(Rc::new(store)), session, app)
        });
        self
    }

    fn is_selected(&self, name: &str) -> bool {
        self.services
            .config()
            .get::<SessionConfig>()
            .is_some_and(|session| session.driver.name().eq_ignore_ascii_case(name))
    }
}

impl<'a> Registrar<'a> {
    /// Returns the session driver registry, to add a driver of your own.
    ///
    /// Available with the `session` feature.
    #[inline]
    pub fn sessions(&mut self) -> SessionDrivers<'_, 'a> {
        SessionDrivers { services: self }
    }
}

/// Registers the backend for the configured built-in driver, or a failure
/// for a custom name that a provider or the application must register.
pub(crate) fn register(services: &mut Registrar<'_>) {
    let Some(session) = services.config().get::<SessionConfig>() else {
        return;
    };
    match session.driver.clone() {
        SessionDriver::Cookie => {
            services.singleton_with::<SessionBackend>(async |resolver| {
                let (session, app) = configs(resolver.config())?;
                SessionBackend::new(BackendKind::Cookie, session, app)
            });
        }
        SessionDriver::File => {
            services.singleton_with::<SessionBackend>(async |resolver| {
                let (session, app) = configs(resolver.config())?;
                let store = FileStore::new(session.files_path(app));
                SessionBackend::new(BackendKind::Store(Rc::new(store)), session, app)
            });
        }
        SessionDriver::Memory => {
            services.instance(MemoryStore::default());
            services.singleton_with::<SessionBackend>(async |resolver| {
                let store = resolver.owned::<MemoryStore>().await?;
                let (session, app) = configs(resolver.config())?;
                SessionBackend::new(BackendKind::Store(Rc::new(store)), session, app)
            });
        }
        SessionDriver::Custom(name) => {
            services.singleton_with::<SessionBackend>(async move |_| Err(Error::internal(UnknownDriver(name.clone()))));
        }
    }
}

fn configs(config: &crate::config::Config) -> Result<(&SessionConfig, &AppConfig), Error> {
    let session = config
        .get::<SessionConfig>()
        .ok_or_else(|| Error::internal(MissingSection("session")))?;
    let app = config
        .get::<AppConfig>()
        .ok_or_else(|| Error::internal(MissingSection("app")))?;
    Ok((session, app))
}

/// A section the session backend reads wasn't loaded.
#[derive(Debug, thiserror::Error)]
#[error("the `{0}` config section isn't loaded")]
struct MissingSection(&'static str);

/// `SESSION_DRIVER` names a driver nothing registers.
#[derive(Clone, Debug, thiserror::Error)]
#[error("the session driver `{0}` isn't registered; register it with `services.sessions().extend(\"{0}\", ...)`")]
pub struct UnknownDriver(String);
