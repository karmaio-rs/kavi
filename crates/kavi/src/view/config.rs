//! Configuring views once per process: namespaces, shared data, and the
//! template environment.

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use minijinja::Environment;
use serde::Serialize;

use super::{
    data::to_value,
    finder::{Finder, ViewSource},
};
use crate::{Error, config::AppConfig};

/// A hook that adds filters and functions to every worker's environment.
pub(crate) type Configure = Arc<dyn Fn(&mut Environment<'static>) + Send + Sync>;

/// Configures the application's views: namespaces, data shared with every
/// view, and filters and functions of your own.
///
/// The application receives it in
/// [`Configuration::with_views`](crate::foundation::Configuration::with_views),
/// and a package's provider in [`Provider::views`](crate::service::Provider::views).
/// Providers run first, in order, then the application.
///
/// ```rust
/// use kavi::config::Config;
/// use kavi::view::ViewConfig;
///
/// fn views(views: &mut ViewConfig, _config: &Config) {
///     views
///         .share("support_email", "support@example.com")
///         .namespace("mail", "resources/mail")
///         .minijinja(|environment| {
///             environment.add_filter("money", |cents: i64| format!("${}.{:02}", cents / 100, cents % 100));
///         });
/// }
/// ```
pub struct ViewConfig {
    base_path: PathBuf,
    namespaces: BTreeMap<String, ViewSource>,
    shared: BTreeMap<String, minijinja::Value>,
    hooks: Vec<Configure>,
    failure: Option<String>,
}

impl ViewConfig {
    pub(crate) fn new(base_path: PathBuf) -> Self {
        Self {
            base_path,
            namespaces: BTreeMap::new(),
            shared: BTreeMap::new(),
            hooks: Vec::new(),
            failure: None,
        }
    }

    /// Shares a value with every view the application renders, under `name`.
    /// A view's own data, and data shared for its request, take precedence
    /// when names match.
    ///
    /// To share a value with the views of one request, such as the signed-in
    /// user, call [`view::share`](super::share) from a middleware instead. A
    /// value that can't be serialized stops startup.
    pub fn share(&mut self, name: &str, value: impl Serialize) -> &mut Self {
        match to_value(&value) {
            Ok(value) => {
                self.shared.insert(name.to_owned(), value);
            }
            Err(reason) => {
                self.failure
                    .get_or_insert_with(|| format!("the shared view data `{name}` can't be serialized: {reason}"));
            }
        }
        self
    }

    /// Finds views named `namespace::name` in a directory, or in files
    /// embedded with [`crate::embed!`], replacing any source for the
    /// namespace. A relative directory resolves against the application's
    /// base path.
    ///
    /// A package embeds its views so a deployed binary has them, as in
    /// `views.namespace("billing", kavi::embed!("resources/views"))`. The
    /// application overrides one with its own file at
    /// `resources/views/vendor/billing/invoice.html`.
    pub fn namespace(&mut self, namespace: &str, source: impl Into<ViewSource>) -> &mut Self {
        let source = match source.into() {
            ViewSource::Directory(directory) if directory.is_relative() => {
                ViewSource::Directory(self.base_path.join(directory))
            }
            source => source,
        };
        self.namespaces.insert(namespace.to_owned(), source);
        self
    }

    /// Configures the template environment, such as to add filters and
    /// functions of your own.
    ///
    /// Each call adds to the environment, so a package and the application can
    /// each configure it. The hook runs once on each worker. Kavi re-exports
    /// MiniJinja at [`kavi::view::minijinja`](super::minijinja).
    pub fn minijinja(&mut self, configure: impl Fn(&mut Environment<'static>) + Send + Sync + 'static) -> &mut Self {
        self.hooks.push(Arc::new(configure));
        self
    }

    /// Resolves the configuration for the application's views directory.
    pub(crate) fn finish(self, app: &AppConfig) -> Result<Views, Error> {
        if let Some(failure) = self.failure {
            return Err(Error::internal(ViewConfigError(failure)));
        }
        Ok(Views {
            finder: Arc::new(Finder::new(app.resources_path("views"), self.namespaces)),
            shared: self.shared,
            hooks: self.hooks,
            app_name: app.name.clone(),
            app_url: app.url.to_string(),
            debug: app.debug,
        })
    }

    /// Returns the base path relative directories resolve against.
    #[inline]
    #[must_use]
    pub fn base_path(&self) -> &Path {
        &self.base_path
    }
}

impl fmt::Debug for ViewConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewConfig")
            .field("namespaces", &self.namespaces)
            .field("shared", &self.shared.keys().collect::<Vec<_>>())
            .field("hooks", &self.hooks.len())
            .finish_non_exhaustive()
    }
}

/// The view configuration couldn't be resolved.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ViewConfigError(String);

/// The resolved view configuration, shared by every worker.
pub(crate) struct Views {
    pub(crate) finder: Arc<Finder>,
    pub(crate) shared: BTreeMap<String, minijinja::Value>,
    pub(crate) hooks: Vec<Configure>,
    pub(crate) app_name: String,
    pub(crate) app_url: String,
    pub(crate) debug: bool,
}

impl fmt::Debug for Views {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Views")
            .field("finder", &self.finder)
            .field("shared", &self.shared.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}
