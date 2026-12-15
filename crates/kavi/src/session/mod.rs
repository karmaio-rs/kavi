//! Remembering a visitor from one request to the next.
//!
//! HTTP is stateless, so a session is how an application remembers who is
//! signed in, or which message to show after a redirect. Read the request's
//! [`Session`] with [`RequestExt::session`](crate::http::RequestExt::session):
//!
//! ```rust
//! use kavi::prelude::*;
//!
//! #[controller]
//! async fn theme(request: &mut Request) -> Result<&'static str, Error> {
//!     let session = request.session()?;
//!     session.put("theme", "dark")?;
//!     session.flash("status", "Saved!")?;
//!     Ok("saved")
//! }
//! ```
//!
//! The session's values are JSON, addressed by dot-notation keys such as
//! `user.name` or `cart.items.0`. Values the session keeps for the framework
//! start with `_`, such as the CSRF token in `_token`.
//!
//! The [`SessionConfig`] section, read from the `SESSION_*` variables, decides
//! where sessions are kept and how the session cookie is sent. The session is
//! read when its request starts and saved whole when the controller returns.
//! When two requests for the same session overlap, the one that finishes last
//! overwrites the other's changes, so keep data that concurrent requests
//! change somewhere else, such as a database.

mod config;
pub(crate) mod drivers;
mod errors;
pub(crate) mod flash;
mod forgery;
mod middleware;
mod path;
mod store;

use std::{cell::RefCell, fmt, rc::Rc};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

pub use config::{Lottery, SessionConfig, SessionDriver};
pub use drivers::{SessionDrivers, UnknownDriver};
pub use errors::Errors;
pub(crate) use errors::FlashedErrors;
pub use forgery::{RequestForgeryOptions, TokenMismatch, csrf_token, prevent_request_forgery};
pub use middleware::{CookieTooLarge, start_session};
pub use store::{Identity, MemoryStore, SessionStore};

use crate::{Error, context, crypt::RandomError};

/// How many characters a session ID and a CSRF token hold.
pub(crate) const ID_LENGTH: usize = 40;

/// The key that holds the CSRF token.
pub(crate) const TOKEN: &str = "_token";
/// The key that holds the keys flashed for the next request.
const FLASH_NEW: &str = "_flash.new";
/// The key that holds the keys flashed for this request, removed when it is saved.
const FLASH_OLD: &str = "_flash.old";
/// The key that holds the last page this session visited.
const PREVIOUS_URL: &str = "_previous.url";
/// The key that holds the input a previous form submission flashed.
pub(crate) const OLD_INPUT: &str = "_old_input";

/// The session of the current request. Clones share the same session.
///
/// Changes stay in memory until the request's response is ready, when the
/// whole session is saved. A session belongs to one request on one worker, so
/// it is neither `Send` nor `Sync`.
#[derive(Clone)]
pub struct Session {
    state: Rc<RefCell<State>>,
}

/// Whether a session existed in its store when its request started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Write {
    /// The request read the session from the store, though another request
    /// may have destroyed it since.
    Existing,
    /// The session is new, or has a new ID, so the store hasn't seen it.
    New,
}

struct State {
    id: String,
    values: Map<String, Value>,
    /// Whether the store held the session when the request started.
    origin: Write,
    /// The ID the session started with, once it has a new one. That ID's
    /// stored data is destroyed when the session is saved.
    replaced: Option<String>,
    /// Whether `start_session` saved the session, after which changes are lost.
    saved: bool,
}

impl Session {
    /// Starts a request's session from what the store held, adding a CSRF token when it has none.
    pub(crate) fn start(id: String, values: Map<String, Value>, origin: Write) -> Result<Self, RandomError> {
        let mut state = State {
            id,
            values,
            origin,
            replaced: None,
            saved: false,
        };
        if path::get(&state.values, TOKEN).is_none_or(Value::is_null) {
            let token = crate::crypt::random_alphanumeric(ID_LENGTH)?;
            state.put(TOKEN, Value::String(token));
        }
        Ok(Self {
            state: Rc::new(RefCell::new(state)),
        })
    }

    /// Ages the flash data and returns what to store once the request is handled.
    pub(crate) fn save(&self) -> Saved {
        let mut state = self.state.borrow_mut();
        state.saved = true;
        for key in state.flash_keys(FLASH_OLD) {
            path::forget(&mut state.values, &key);
        }
        let new = state.flash_keys(FLASH_NEW);
        state.put(FLASH_OLD, Value::from(new));
        state.put(FLASH_NEW, Value::Array(Vec::new()));
        let destroy = state.replaced.take();
        Saved {
            id: state.id.clone(),
            values: state.values.clone(),
            write: if destroy.is_some() { Write::New } else { state.origin },
            destroy,
        }
    }

    /// Records the last page the session visited.
    pub(crate) fn set_previous_url(&self, url: &str) {
        self.state.borrow_mut().put(PREVIOUS_URL, Value::String(url.to_owned()));
    }

    /// Returns the session's ID.
    ///
    /// The ID lasts across requests until [`Self::regenerate`] or
    /// [`Self::invalidate`] replaces it. It grants the same access as the
    /// user's password, so never show or log it.
    pub fn id(&self) -> String {
        self.state.borrow().id.clone()
    }

    /// Returns the value at a dot-notation key, such as `user.name`.
    ///
    /// A numeric segment reads a list's item, as in `cart.items.0`. Returns
    /// `None` when the key is missing or its value isn't a `T`.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        // Clone before deserializing, so the session isn't borrowed while `T` builds.
        let value = path::get(&self.state.borrow().values, key)?.clone();
        T::deserialize(value).ok()
    }

    /// Returns whether the session has a value other than `null` at the key.
    pub fn has(&self, key: &str) -> bool {
        path::get(&self.state.borrow().values, key).is_some_and(|value| !value.is_null())
    }

    /// Returns whether the session has the key, even with a `null` value.
    pub fn exists(&self, key: &str) -> bool {
        path::get(&self.state.borrow().values, key).is_some()
    }

    /// Stores a value at a dot-notation key, creating the objects the key names.
    ///
    /// A numeric segment replaces a list's item, or appends an item when it is
    /// the list's next index.
    ///
    /// # Errors
    /// Returns the serialization error when the value can't be JSON, such as a
    /// map whose keys aren't strings. The session is unchanged then.
    pub fn put(&self, key: &str, value: impl Serialize) -> Result<(), serde_json::Error> {
        let value = serde_json::to_value(value)?;
        self.state.borrow_mut().put(key, value);
        Ok(())
    }

    /// Removes the value at a key and returns it.
    ///
    /// Returns `None` when the key is missing. A value that isn't a `T` stays
    /// in the session.
    pub fn pull<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        let value = self.get(key)?;
        self.forget(key);
        Some(value)
    }

    /// Removes the value at a dot-notation key.
    ///
    /// A list's item becomes `null` instead, so the items after it keep their indexes.
    pub fn forget(&self, key: &str) {
        path::forget(&mut self.state.borrow_mut().values, key);
    }

    /// Removes every value except the CSRF token.
    pub fn flush(&self) {
        self.state.borrow_mut().values.retain(|key, _| key == TOKEN);
    }

    /// Returns a copy of every value, including the framework's own keys.
    pub fn all(&self) -> Map<String, Value> {
        self.state.borrow().values.clone()
    }

    /// Stores a value for this request and the next one only, such as a
    /// status message shown after a redirect.
    ///
    /// # Errors
    /// Returns the serialization error, as [`Self::put`] does.
    pub fn flash(&self, key: &str, value: impl Serialize) -> Result<(), serde_json::Error> {
        let value = serde_json::to_value(value)?;
        let mut state = self.state.borrow_mut();
        state.put(key, value);
        state.update_flash(FLASH_NEW, |keys| push_unique(keys, key));
        state.update_flash(FLASH_OLD, |keys| keys.retain(|old| old != key));
        Ok(())
    }

    /// Stores a value for this request only.
    ///
    /// # Errors
    /// Returns the serialization error, as [`Self::put`] does.
    pub fn now(&self, key: &str, value: impl Serialize) -> Result<(), serde_json::Error> {
        let value = serde_json::to_value(value)?;
        let mut state = self.state.borrow_mut();
        state.put(key, value);
        state.update_flash(FLASH_OLD, |keys| push_unique(keys, key));
        Ok(())
    }

    /// Keeps all of this request's flash data for another request.
    pub fn reflash(&self) {
        let mut state = self.state.borrow_mut();
        let old = state.flash_keys(FLASH_OLD);
        state.update_flash(FLASH_NEW, |keys| old.iter().for_each(|key| push_unique(keys, key)));
        state.put(FLASH_OLD, Value::Array(Vec::new()));
    }

    /// Keeps some of this request's flash data for another request, such as
    /// `session.keep(["status"])`.
    pub fn keep(&self, keys: impl IntoIterator<Item = impl AsRef<str>>) {
        let keep: Vec<String> = keys.into_iter().map(|key| key.as_ref().to_owned()).collect();
        let mut state = self.state.borrow_mut();
        state.update_flash(FLASH_NEW, |keys| keep.iter().for_each(|key| push_unique(keys, key)));
        state.update_flash(FLASH_OLD, |keys| keys.retain(|key| !keep.contains(key)));
    }

    /// Returns the session's CSRF token, or an empty string when it has none.
    pub fn token(&self) -> String {
        self.get(TOKEN).unwrap_or_default()
    }

    /// Replaces the CSRF token with a new one.
    ///
    /// # Errors
    /// Returns [`RandomError`] when the operating system can't provide random bytes.
    pub fn regenerate_token(&self) -> Result<(), RandomError> {
        let token = crate::crypt::random_alphanumeric(ID_LENGTH)?;
        self.state.borrow_mut().put(TOKEN, Value::String(token));
        Ok(())
    }

    /// Gives the session a new ID and CSRF token, keeping its values.
    ///
    /// Call it when a user signs in, so an ID planted before the sign-in can't
    /// be used afterward. The data stored under the old ID is destroyed when
    /// the session is saved. The `cookie` driver keeps nothing on the server,
    /// so with it, a copy of an earlier cookie still works until it expires.
    ///
    /// # Errors
    /// Returns [`RandomError`] when the operating system can't provide random bytes.
    pub fn regenerate(&self) -> Result<(), RandomError> {
        let id = crate::crypt::random_alphanumeric(ID_LENGTH)?;
        let token = crate::crypt::random_alphanumeric(ID_LENGTH)?;
        self.state.borrow_mut().migrate(id, token);
        Ok(())
    }

    /// Removes every value and gives the session a new ID and CSRF token,
    /// such as when a user signs out.
    ///
    /// # Errors
    /// Returns [`RandomError`] when the operating system can't provide random bytes.
    pub fn invalidate(&self) -> Result<(), RandomError> {
        let id = crate::crypt::random_alphanumeric(ID_LENGTH)?;
        let token = crate::crypt::random_alphanumeric(ID_LENGTH)?;
        let mut state = self.state.borrow_mut();
        state.values.clear();
        state.migrate(id, token);
        Ok(())
    }

    /// Returns the full URL of the last page this session visited, or `None`
    /// before the first.
    ///
    /// The session records the URL of each routed `GET` request that isn't
    /// an `XMLHttpRequest` or a prefetch.
    pub fn previous_url(&self) -> Option<String> {
        self.get(PREVIOUS_URL)
    }

    /// Returns the input a previous form submission flashed, at a
    /// dot-notation path such as `email` or `address.city`.
    ///
    /// Use it to fill a form again after a failed submission. Returns `None`
    /// when the field wasn't flashed or its value isn't a `T`. Reading it
    /// doesn't consume it.
    pub fn old<T: DeserializeOwned>(&self, path: &str) -> Option<T> {
        let value = {
            let state = self.state.borrow();
            let Value::Object(input) = state.values.get(OLD_INPUT)? else {
                return None;
            };
            path::get(input, path)?.clone()
        };
        T::deserialize(value).ok()
    }

    /// Returns the field errors flashed by the last failed form submission.
    ///
    /// Reading a form that fails validation redirects back to it, flashing
    /// the errors. The page shows them next to their fields:
    ///
    /// ```rust,ignore
    /// let errors = session.errors();
    /// if let Some(message) = errors.first("email") {
    ///     // Show the message under the email field.
    /// }
    /// ```
    ///
    /// The errors are those of forms without a name. Read a named form's,
    /// from `#[input(form = "login")]`, with `errors().form("login")`.
    pub fn errors(&self) -> Errors {
        let flashed = self.get::<FlashedErrors>(crate::validation::ERRORS);
        Errors::new(flashed, None)
    }

    /// Returns the session of the current request, or `None` without one or
    /// once it is saved, because changes made then would be lost.
    pub(crate) fn current() -> Option<Self> {
        let session = context::installed()?.get::<Self>()?;
        (!session.state.borrow().saved).then(|| Self::clone(&session))
    }
}

impl State {
    fn put(&mut self, key: &str, value: Value) {
        path::insert(&mut self.values, key, value);
    }

    fn migrate(&mut self, id: String, token: String) {
        let old = std::mem::replace(&mut self.id, id);
        self.replaced.get_or_insert(old);
        self.put(TOKEN, Value::String(token));
    }

    fn flash_keys(&self, key: &str) -> Vec<String> {
        path::get(&self.values, key)
            .and_then(|keys| Vec::<String>::deserialize(keys).ok())
            .unwrap_or_default()
    }

    fn update_flash(&mut self, key: &str, update: impl FnOnce(&mut Vec<String>)) {
        let mut keys = self.flash_keys(key);
        update(&mut keys);
        self.put(key, Value::from(keys));
    }
}

/// A session ID grants the same access as the user's password, so `Debug` doesn't show it.
impl fmt::Debug for Session {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Session").finish_non_exhaustive()
    }
}

/// A session as the middleware stores it once the request is handled.
pub(crate) struct Saved {
    pub(crate) id: String,
    pub(crate) values: Map<String, Value>,
    /// [`Write::New`] once the session has a new ID, which the store has never seen.
    pub(crate) write: Write,
    /// The stored ID to destroy, because the session has a new ID.
    pub(crate) destroy: Option<String>,
}

fn push_unique(keys: &mut Vec<String>, key: &str) {
    if !keys.iter().any(|existing| existing == key) {
        keys.push(key.to_owned());
    }
}

/// The request has no session, because `start_session` didn't run for it,
/// or its session was already saved, because the code reading it runs
/// outside `start_session`.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error(
    "the request has no session, or it was already saved; register `start_session` for the route, inside any \
     middleware that reads the session or flashes to it"
)]
pub struct NoSession;

/// Returns the session of the current request.
///
/// # Errors
/// Returns a `500` with a [`NoSession`] source when the request has no session.
pub(crate) fn of_request() -> Result<Session, Error> {
    Session::current().ok_or_else(|| Error::internal(NoSession))
}
