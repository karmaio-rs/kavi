//! Where sessions are kept: the store contract and the `file` and `memory` stores.

use std::{
    collections::HashMap,
    io,
    net::IpAddr,
    path::PathBuf,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

use jiff::SignedDuration;
use serde_json::Value;

use super::Write;
use crate::{Error, service::ServiceRef, service::generated::LocalFuture};

/// Keeps session payloads by session ID. Implement it to add a session driver.
///
/// The built-in drivers are `cookie`, `file`, and `memory`. A package adds
/// another, such as Memcached, by implementing this trait for a service and
/// registering the service's factory under a driver name with
/// [`SessionDrivers::extend`](super::SessionDrivers::extend):
///
/// ```rust
/// use jiff::SignedDuration;
/// use kavi::{Error, http::session::{Identity, SessionStore, Write}};
///
/// pub struct MemcachedStore { /* a client */ }
///
/// impl SessionStore for MemcachedStore {
///     async fn read(&self, id: &str, lifetime: SignedDuration) -> Result<Option<String>, Error> {
///         // get session:{id}...
///         # Ok(None)
///     }
///
///     async fn write(
///         &self,
///         id: &str,
///         payload: String,
///         lifetime: SignedDuration,
///         _identity: &Identity,
///         write: Write,
///     ) -> Result<(), Error> {
///         // For Write::Existing, `replace` session:{id}, so a destroyed session stays
///         // destroyed. Otherwise, `set` it. Memcached expires it after the lifetime,
///         // so there's no garbage to collect...
///         # Ok(())
///     }
///
///     async fn destroy(&self, id: &str) -> Result<(), Error> {
///         // delete session:{id}...
///         # Ok(())
///     }
/// }
/// ```
///
/// Payloads arrive serialized, and encrypted when `SESSION_ENCRYPT` is on. IDs
/// are 40 ASCII letters and digits, so they are safe in file names and keys.
/// A store runs on the worker that serves the request, so its futures needn't
/// be `Send`. Keep the sessions themselves somewhere every worker reaches,
/// because a browser's requests may reach any worker.
#[allow(async_fn_in_trait)]
pub trait SessionStore: 'static {
    /// Returns the payload of the session `id`, or `None` when it is missing
    /// or has been idle longer than `lifetime`.
    ///
    /// # Errors
    /// Fails when the store can't be read. A missing or expired session isn't an error.
    async fn read(&self, id: &str, lifetime: SignedDuration) -> Result<Option<String>, Error>;

    /// Stores a session's payload.
    ///
    /// Stores that expire data themselves may use `lifetime`. Stores that
    /// keep who a session belongs to may use `identity`, which describes the
    /// request saving it.
    ///
    /// `write` is [`Write::Existing`] when [`Self::read`] found the session at
    /// the start of the request. Another request may have destroyed it since,
    /// such as by signing out; when the store can write a session only while
    /// it is still stored, it should, as the built-in stores do, so the
    /// destroyed session stays destroyed. For [`Write::New`], the store creates
    /// the session or replaces an expired copy.
    ///
    /// # Errors
    /// Fails when the store can't be written.
    async fn write(
        &self,
        id: &str,
        payload: String,
        lifetime: SignedDuration,
        identity: &Identity,
        write: Write,
    ) -> Result<(), Error>;

    /// Removes the session `id`, such as after it got a new ID.
    ///
    /// # Errors
    /// Fails when the store can't be written. A missing session isn't an error.
    async fn destroy(&self, id: &str) -> Result<(), Error>;

    /// Removes every session of the user `user_id`, as [`Identity::user_id`]
    /// gives it, except the session `except`.
    ///
    /// The default does nothing, for stores that can't find sessions by user.
    /// Kavi has no authentication yet, so nothing calls it: it is here so a
    /// store written now can support signing out other devices later.
    ///
    /// # Errors
    /// Fails when the store can't be written.
    async fn destroy_others(&self, user_id: &Value, except: &str) -> Result<(), Error> {
        let _ = (user_id, except);
        Ok(())
    }

    /// Removes sessions that have been idle longer than `lifetime`.
    ///
    /// `start_session` calls it in the background on the requests the
    /// session config's lottery picks. The default does nothing, for stores
    /// that expire data themselves.
    ///
    /// # Errors
    /// Fails when the store can't be cleaned.
    async fn collect_garbage(&self, lifetime: SignedDuration) -> Result<(), Error> {
        let _ = lifetime;
        Ok(())
    }
}

/// A store resolved from the application's services.
impl<S: SessionStore + ?Sized> SessionStore for ServiceRef<S> {
    #[inline]
    async fn read(&self, id: &str, lifetime: SignedDuration) -> Result<Option<String>, Error> {
        S::read(self, id, lifetime).await
    }

    #[inline]
    async fn write(
        &self,
        id: &str,
        payload: String,
        lifetime: SignedDuration,
        identity: &Identity,
        write: Write,
    ) -> Result<(), Error> {
        S::write(self, id, payload, lifetime, identity, write).await
    }

    #[inline]
    async fn destroy(&self, id: &str) -> Result<(), Error> {
        S::destroy(self, id).await
    }

    #[inline]
    async fn destroy_others(&self, user_id: &Value, except: &str) -> Result<(), Error> {
        S::destroy_others(self, user_id, except).await
    }

    #[inline]
    async fn collect_garbage(&self, lifetime: SignedDuration) -> Result<(), Error> {
        S::collect_garbage(self, lifetime).await
    }
}

/// Who a session belongs to, as of the request that saves it.
///
/// Stores may keep it so users can see where they are signed in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub(super) ip_address: Option<IpAddr>,
    pub(super) user_agent: Option<String>,
    pub(super) user_id: Option<Value>,
}

impl Identity {
    /// Returns the client's IP address, or `None` when it isn't known.
    #[inline]
    pub fn ip_address(&self) -> Option<IpAddr> {
        self.ip_address
    }

    /// Returns the client's `User-Agent` header, up to its first 500
    /// characters, or `None` without one.
    #[inline]
    pub fn user_agent(&self) -> Option<&str> {
        self.user_agent.as_deref()
    }

    /// Returns the ID of the user signed in with the session, or `None` for a guest.
    ///
    /// Kavi has no authentication yet, so this is always `None` for now.
    #[inline]
    pub fn user_id(&self) -> Option<&Value> {
        self.user_id.as_ref()
    }
}

/// A [`SessionStore`] behind a pointer, with boxed futures.
pub(crate) trait ErasedStore {
    fn read<'a>(&'a self, id: &'a str, lifetime: SignedDuration) -> LocalFuture<'a, Result<Option<String>, Error>>;
    fn write<'a>(
        &'a self,
        id: &'a str,
        payload: String,
        lifetime: SignedDuration,
        identity: &'a Identity,
        write: Write,
    ) -> LocalFuture<'a, Result<(), Error>>;
    fn destroy<'a>(&'a self, id: &'a str) -> LocalFuture<'a, Result<(), Error>>;
    fn collect_garbage(&self, lifetime: SignedDuration) -> LocalFuture<'_, Result<(), Error>>;
}

impl<S: SessionStore> ErasedStore for S {
    fn read<'a>(&'a self, id: &'a str, lifetime: SignedDuration) -> LocalFuture<'a, Result<Option<String>, Error>> {
        Box::pin(SessionStore::read(self, id, lifetime))
    }

    fn write<'a>(
        &'a self,
        id: &'a str,
        payload: String,
        lifetime: SignedDuration,
        identity: &'a Identity,
        write: Write,
    ) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(SessionStore::write(self, id, payload, lifetime, identity, write))
    }

    fn destroy<'a>(&'a self, id: &'a str) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(SessionStore::destroy(self, id))
    }

    fn collect_garbage(&self, lifetime: SignedDuration) -> LocalFuture<'_, Result<(), Error>> {
        Box::pin(SessionStore::collect_garbage(self, lifetime))
    }
}

/// Keeps each session in a file named by its ID. This is the `file` driver.
#[derive(Clone, Debug)]
pub(crate) struct FileStore {
    directory: PathBuf,
}

impl FileStore {
    /// Keeps sessions in `directory`, creating it when needed.
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self { directory }
    }
}

impl SessionStore for FileStore {
    async fn read(&self, id: &str, lifetime: SignedDuration) -> Result<Option<String>, Error> {
        let path = self.directory.join(id);
        let Ok(metadata) = karmaio::fs::metadata(&path).await else {
            return Ok(None);
        };
        if metadata
            .modified()
            .map_or(true, |modified| is_expired(modified, lifetime))
        {
            return Ok(None);
        }
        match karmaio::fs::read(&path).await {
            Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn write(
        &self,
        id: &str,
        payload: String,
        _lifetime: SignedDuration,
        _identity: &Identity,
        write: Write,
    ) -> Result<(), Error> {
        static WRITES: AtomicU64 = AtomicU64::new(0);

        // Only rewrite a session that's still stored, so a request in flight during a sign-out can't store it again.
        let path = self.directory.join(id);
        if write == Write::Existing && !exists(&path).await? {
            return Ok(());
        }
        karmaio::fs::create_dir_all(&self.directory).await?;

        // Readers see a whole session, because a complete temporary file replaces it.
        // Each write has its own temporary file, so concurrent writes can't mix.
        let count = WRITES.fetch_add(1, Ordering::Relaxed);
        let temporary = self.directory.join(format!(".{id}.{}.{count}.tmp", std::process::id()));
        let karmaio::buf::BufResult(written, _) = karmaio::fs::write(&temporary, payload.into_bytes()).await;
        let written = match written {
            Ok(()) => karmaio::fs::rename(&temporary, &path).await,
            Err(error) => Err(error),
        };
        if written.is_err() {
            let _ = karmaio::fs::remove_file(&temporary).await;
        }
        Ok(written?)
    }

    async fn destroy(&self, id: &str) -> Result<(), Error> {
        match karmaio::fs::remove_file(self.directory.join(id)).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    async fn collect_garbage(&self, lifetime: SignedDuration) -> Result<(), Error> {
        let Ok(mut entries) = karmaio::fs::read_dir(&self.directory).await else {
            return Ok(());
        };
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Leave files such as `.gitignore` alone, but clean up abandoned temporary files.
            if name.starts_with('.') && !name.ends_with(".tmp") {
                continue;
            }
            let expired = entry
                .metadata()
                .await
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .is_some_and(|modified| is_expired(modified, lifetime));
            if expired {
                let _ = karmaio::fs::remove_file(entry.path()).await;
            }
        }
        Ok(())
    }
}

async fn exists(path: &std::path::Path) -> Result<bool, io::Error> {
    match karmaio::fs::metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn is_expired(modified: SystemTime, lifetime: SignedDuration) -> bool {
    SystemTime::now().duration_since(modified).unwrap_or_default() > crate::support::duration::to_std(lifetime)
}

/// Keeps sessions in the process's memory. This is the `memory` driver, for tests.
///
/// One store serves every worker, because a browser's requests may reach any
/// of them. Sessions are lost when the process exits. With the `memory`
/// driver, inject it as `&MemoryStore` to inspect sessions in a test.
#[derive(Debug, Default)]
pub struct MemoryStore {
    sessions: Mutex<HashMap<String, Stored>>,
}

#[derive(Debug)]
struct Stored {
    payload: String,
    written: SystemTime,
    user_id: Option<Value>,
}

impl MemoryStore {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Stored>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns how many sessions the store holds, expired ones included.
    pub fn len(&self) -> usize {
        self.sessions().len()
    }

    /// Returns whether the store holds no sessions.
    pub fn is_empty(&self) -> bool {
        self.sessions().is_empty()
    }
}

impl SessionStore for MemoryStore {
    async fn read(&self, id: &str, lifetime: SignedDuration) -> Result<Option<String>, Error> {
        Ok(self
            .sessions()
            .get(id)
            .filter(|stored| !is_expired(stored.written, lifetime))
            .map(|stored| stored.payload.clone()))
    }

    async fn write(
        &self,
        id: &str,
        payload: String,
        _lifetime: SignedDuration,
        identity: &Identity,
        write: Write,
    ) -> Result<(), Error> {
        let mut sessions = self.sessions();
        if write == Write::Existing && !sessions.contains_key(id) {
            return Ok(());
        }
        sessions.insert(
            id.to_owned(),
            Stored {
                payload,
                written: SystemTime::now(),
                user_id: identity.user_id().cloned(),
            },
        );
        Ok(())
    }

    async fn destroy(&self, id: &str) -> Result<(), Error> {
        self.sessions().remove(id);
        Ok(())
    }

    async fn destroy_others(&self, user_id: &Value, except: &str) -> Result<(), Error> {
        self.sessions()
            .retain(|id, stored| id == except || stored.user_id.as_ref() != Some(user_id));
        Ok(())
    }

    async fn collect_garbage(&self, lifetime: SignedDuration) -> Result<(), Error> {
        self.sessions()
            .retain(|_, stored| !is_expired(stored.written, lifetime));
        Ok(())
    }
}
