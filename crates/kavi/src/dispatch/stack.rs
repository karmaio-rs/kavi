use std::any::{TypeId, type_name};

use crate::dispatch::{IntoMiddleware, Middleware, MiddlewareFactory, defer_middleware};

/// The application middleware of one worker, which runs before routing.
///
/// Only the application adds middleware here, in [`crate::foundation::Configuration::with_middleware`].
/// Start from Kavi's recommended stack, then adjust it by type:
///
/// ```rust
/// use jiff::SignedDuration;
/// use kavi::{Application, http::middleware::{DefaultsOptions, defaults, method_override, request_timeout}};
///
/// let configuration = Application::configure().with_middleware(|stack, _config| {
///     stack.push(defaults(DefaultsOptions::new()));
///     stack.replace(request_timeout(SignedDuration::from_secs(10)))?;
///     stack.remove::<method_override>()?;
///     Ok(())
/// });
/// ```
///
/// Middleware that should only wrap routes belongs on the router. An
/// exclusive middleware here, such as `body_limit`, is a default for every
/// route chain instead: it runs after routing, and a route's own instance
/// replaces it.
#[derive(Default)]
pub struct MiddlewareStack {
    pub(crate) entries: Vec<MiddlewareFactory>,
}

/// A stack edit targeted a middleware type that isn't on it exactly once.
#[derive(Debug, thiserror::Error)]
pub enum StackError {
    /// The stack holds no middleware of this type.
    #[error("the middleware stack has no `{0}`")]
    Missing(&'static str),
    /// The stack holds several middleware of this type, so the edit is ambiguous.
    #[error("the middleware stack has more than one `{0}`")]
    Ambiguous(&'static str),
}

impl MiddlewareStack {
    /// Appends middleware, or a group's members, in execution order.
    #[track_caller]
    pub fn push(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        self.entries.extend(middleware.into_group().into_entries());
        self
    }

    /// Inserts middleware, or a group's members, before everything else.
    #[track_caller]
    pub fn prepend(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        self.entries.splice(0..0, middleware.into_group().into_entries());
        self
    }

    /// Inserts middleware just outside the one of type `T`.
    ///
    /// # Errors
    /// Returns [`StackError`] unless the stack holds exactly one `T`.
    #[track_caller]
    pub fn insert_before<T: Middleware>(&mut self, middleware: impl IntoMiddleware) -> Result<&mut Self, StackError> {
        let at = self.position::<T>()?;
        self.entries.splice(at..at, middleware.into_group().into_entries());
        Ok(self)
    }

    /// Inserts middleware just inside the one of type `T`.
    ///
    /// # Errors
    /// Returns [`StackError`] unless the stack holds exactly one `T`.
    #[track_caller]
    pub fn insert_after<T: Middleware>(&mut self, middleware: impl IntoMiddleware) -> Result<&mut Self, StackError> {
        let at = self.position::<T>()? + 1;
        self.entries.splice(at..at, middleware.into_group().into_entries());
        Ok(self)
    }

    /// Replaces the middleware of `middleware`'s own type, keeping its position.
    ///
    /// Use it to reconfigure a middleware, such as `cors` with other options.
    ///
    /// # Errors
    /// Returns [`StackError`] unless the stack holds exactly one of that type.
    #[track_caller]
    pub fn replace<M: Middleware>(&mut self, middleware: M) -> Result<&mut Self, StackError> {
        let at = self.position::<M>()?;
        self.entries[at] = defer_middleware(middleware);
        Ok(self)
    }

    /// Removes the middleware of type `T`.
    ///
    /// # Errors
    /// Returns [`StackError`] unless the stack holds exactly one `T`.
    pub fn remove<T: Middleware>(&mut self) -> Result<&mut Self, StackError> {
        let at = self.position::<T>()?;
        self.entries.remove(at);
        Ok(self)
    }

    fn position<T: Middleware>(&self) -> Result<usize, StackError> {
        let mut matches = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.type_id() == TypeId::of::<T>());
        match (matches.next(), matches.next()) {
            (Some((at, _)), None) => Ok(at),
            (None, _) => Err(StackError::Missing(type_name::<T>())),
            (Some(_), Some(_)) => Err(StackError::Ambiguous(type_name::<T>())),
        }
    }
}
