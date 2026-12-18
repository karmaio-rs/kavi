//! Typed configuration sections loaded from the environment.
//!
//! A section is a struct that derives [`Section`], with an `#[env(..)]`
//! attribute naming the variable behind each field:
//!
//! ```rust
//! use jiff::SignedDuration;
//! use kavi::config::{Config, Environment, Secret, Section, Sections};
//!
//! #[derive(Debug, Section)]
//! pub struct StripeConfig {
//!     #[env("STRIPE_KEY")]
//!     pub key: Secret<String>,
//!     #[env("STRIPE_TIMEOUT", default = "10s")]
//!     pub timeout: SignedDuration,
//!     #[env("STRIPE_REGIONS", separator = ",", default = "us")]
//!     pub regions: Vec<String>,
//!     #[env("STRIPE_ACCOUNT")]
//!     pub account: Option<String>,
//! }
//!
//! let mut sections = Sections::new();
//! sections.add::<StripeConfig>();
//! let environment = Environment::empty().set("STRIPE_KEY", "sk_test").set("STRIPE_REGIONS", "us, eu");
//! let config = Config::load(&sections, &environment)?;
//! let stripe = config.get::<StripeConfig>().expect("declared above");
//! assert_eq!(stripe.timeout, SignedDuration::from_secs(10));
//! assert_eq!(stripe.regions, ["us", "eu"]);
//! # Ok::<(), kavi::config::ConfigError>(())
//! ```
//!
//! Providers declare the sections they read, and the application loads every
//! declared section once per process, before any service is registered. A
//! missing or invalid variable stops startup, and every problem across every
//! section is reported together. Loaded sections are shared by all workers;
//! inject one as `&StripeConfig`, or read it ambiently with
//! [`crate::config()`].
//!
//! Field types implement [`FromEnv`], or are an `Option`, a `Vec`, or a
//! [`Secret`] of such a type. Values are read from the process environment by
//! default; see [`Environment`].

mod app;
mod dotenv;
mod environment;
mod field;
mod secret;
mod value;

use std::{
    any::{Any, TypeId, type_name},
    borrow::Cow,
    collections::HashMap,
    fmt,
    sync::Arc,
};

use crate::{
    Error,
    service::{Descriptor, ServiceRef},
};

pub(crate) use app::default_base_path;
pub use app::{AppConfig, AppEnvironment, AppKey, paths};
pub use dotenv::{DotenvError, DotenvProblem};
pub use environment::Environment;
pub use field::{Field, FieldSpec, Loader, Source};
pub use kavi_macros::Section;
pub use secret::Secret;
pub use value::{FromEnv, ValueError};

/// A group of related settings loaded from environment variables.
///
/// Derive it with `#[derive(Section)]`. Each field says where its value
/// comes from:
///
/// - `#[env("VARIABLE")]` reads a variable. Add more names, as in
///   `#[env("DB_URL", "DATABASE_URL")]`, to read the first one that is set.
///   Add `default = "text"` for when none is set, parsed exactly like the
///   variable would be, and `separator = ";"` to split a `Vec` field on
///   something other than `,`. A field without a default that isn't an
///   `Option` must be set.
/// - `#[section(default = expr)]` gives a field no variable sets its value
///   from a Rust expression, and `#[section(default)]` from
///   `Default::default()`.
/// - `#[section(with = function)]` loads a field with a
///   `fn(&mut Loader<'_>) -> Option<T>`, for a value computed from several
///   variables or from a section loaded earlier. Returning `None` without
///   recording a problem reports the field as not loaded.
///
/// `#[section(crate = "framework_alias")]` on the struct supports a renamed
/// Kavi crate.
///
/// ```rust
/// use kavi::config::{AppConfig, Config, Environment, FieldSpec, Loader, Section, Sections};
///
/// #[derive(Section)]
/// struct MailConfig {
///     #[env("MAIL_URL", "SMTP_URL", default = "smtp://localhost")]
///     url: String,
///     #[section(with = load_from)]
///     from: String,
///     #[section(default = 3)]
///     retries: u8,
/// }
///
/// fn load_from(loader: &mut Loader<'_>) -> Option<String> {
///     let from = loader.field::<Option<String>>(FieldSpec::new("MAIL_FROM"))?;
///     let app = loader.section::<AppConfig>()?;
///     Some(from.unwrap_or_else(|| format!("{} <hello@example.com>", app.name)))
/// }
///
/// let mut sections = Sections::new();
/// sections.add::<AppConfig>().add::<MailConfig>();
/// let environment = Environment::empty().set("APP_NAME", "Shop").set("SMTP_URL", "smtp://mail");
/// let config = Config::load(&sections, &environment)?;
/// let mail = config.get::<MailConfig>().unwrap();
/// assert_eq!((mail.url.as_str(), mail.from.as_str(), mail.retries), ("smtp://mail", "Shop <hello@example.com>", 3));
/// # Ok::<(), kavi::config::ConfigError>(())
/// ```
///
/// A section is loaded once per process and shared by every worker, so it
/// must be `Send + Sync`.
pub trait Section: Send + Sync + Sized + 'static {
    /// Loads every field, recording a problem for each one that fails.
    ///
    /// Returns `None` when any field failed. Load every field even after a
    /// failure, so all of a section's problems are reported together.
    fn load(loader: &mut Loader<'_>) -> Option<Self>;
}

/// The sections an application reads, declared before configuration loads.
///
/// Providers declare theirs in `Provider::config`. Declaring a section more
/// than once is harmless.
///
/// Sections load in the order they are first declared, each one followed by
/// its amendments. A section's loader can read the sections declared before
/// it with [`Loader::section`]; the framework's sections, such as
/// [`AppConfig`], are always declared first.
#[derive(Default)]
pub struct Sections {
    declared: Vec<Declared>,
}

struct Declared {
    type_id: TypeId,
    name: &'static str,
    /// `None` when the section is only amended, which is a startup problem.
    load: Option<Box<LoadFn>>,
    amends: Vec<Box<AmendFn>>,
    finish: fn(&'static str, Box<dyn Any + Send + Sync>) -> Loaded,
}

/// Loads one declared section, recording its problems.
type LoadFn = dyn Fn(&mut Loader<'_>) -> Option<Box<dyn Any + Send + Sync>>;

/// Changes one loaded section, recording its problems.
type AmendFn = dyn Fn(&mut (dyn Any + Send + Sync), &mut Loader<'_>);

/// One loaded section, shared by every worker.
struct Loaded {
    name: &'static str,
    value: Arc<dyn Any + Send + Sync>,
    /// Registers the section as an instance, so it can be injected.
    descriptor: fn(&Arc<dyn Any + Send + Sync>) -> Option<Descriptor>,
}

impl Sections {
    /// Creates an empty declaration list.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares that the application reads section `T`.
    ///
    /// Declaring a section that is already declared keeps the first declaration.
    pub fn add<T: Section>(&mut self) -> &mut Self {
        let declared = self.entry::<T>();
        if declared.load.is_none() {
            declared.load = Some(Box::new(|loader| boxed(T::load(loader))));
        }
        self
    }

    /// Declares a section that code builds, for settings environment variables can't express.
    ///
    /// `build` runs in the same pass as every other section. Read variables
    /// through the [`Loader`], with [`Loader::field`] or [`Loader::environment`],
    /// and record problems with [`Loader::invalid`]; returning `None` without a
    /// recorded problem reports the section as invalid. `T` doesn't implement
    /// [`Section`], but it is injected and looked up like one. A later
    /// computation of the same type replaces an earlier declaration and every
    /// amendment declared before it, so the application can replace a
    /// provider's section.
    ///
    /// To change a few fields of a section and keep the rest, use
    /// [`Self::amend`] instead.
    ///
    /// ```rust
    /// use kavi::config::{Config, Environment, FieldSpec, Sections};
    ///
    /// struct Replicas(Vec<String>);
    ///
    /// let mut sections = Sections::new();
    /// sections.compute(|loader| {
    ///     let primary: String = loader.field(FieldSpec::new("DATABASE_URL"))?;
    ///     let mut urls = vec![primary];
    ///     urls.extend(loader.environment().get("REPLICA_URL").map(str::to_owned));
    ///     Some(Replicas(urls))
    /// });
    /// let config = Config::load(&sections, &Environment::empty().set("DATABASE_URL", "postgres://db"))?;
    /// assert_eq!(config.get::<Replicas>().unwrap().0, ["postgres://db"]);
    /// # Ok::<(), kavi::config::ConfigError>(())
    /// ```
    pub fn compute<T, F>(&mut self, build: F) -> &mut Self
    where
        T: Send + Sync + 'static,
        F: Fn(&mut Loader<'_>) -> Option<T> + 'static,
    {
        let declared = self.entry::<T>();
        declared.amends.clear();
        declared.load = Some(Box::new(move |loader| {
            let before = loader.recorded();
            let value = build(loader);
            if value.is_none() && loader.recorded() == before {
                loader.whole_section_invalid("the section couldn't be built");
            }
            boxed(value)
        }));
        self
    }

    /// Changes section `T` after it loads, keeping the fields `change` doesn't set.
    ///
    /// `change` runs right after `T`'s loader, in the same pass, with the
    /// [`Loader`] for reading variables and recording problems. Amendments run
    /// in the order they are declared, and are skipped when `T` fails to load.
    /// `T` must be declared, by the framework, a provider, or the application;
    /// amending a section nothing declares stops startup. A later
    /// [`Self::compute`] of `T` replaces the amendments declared before it.
    ///
    /// ```rust
    /// use kavi::config::{Config, Environment, Section, Sections};
    ///
    /// #[derive(Section)]
    /// struct MailConfig {
    ///     #[env("MAIL_HOST", default = "localhost")]
    ///     host: String,
    ///     #[env("MAIL_PORT", default = "25")]
    ///     port: u16,
    /// }
    ///
    /// let mut sections = Sections::new();
    /// sections.add::<MailConfig>();
    /// sections.amend::<MailConfig>(|mail, _loader| mail.port = 2525);
    /// let config = Config::load(&sections, &Environment::empty())?;
    /// let mail = config.get::<MailConfig>().unwrap();
    /// assert_eq!((mail.host.as_str(), mail.port), ("localhost", 2525));
    /// # Ok::<(), kavi::config::ConfigError>(())
    /// ```
    pub fn amend<T: Send + Sync + 'static>(&mut self, change: impl Fn(&mut T, &mut Loader<'_>) + 'static) -> &mut Self {
        self.entry::<T>().amends.push(Box::new(move |section, loader| {
            if let Some(section) = section.downcast_mut::<T>() {
                change(section, loader);
            }
        }));
        self
    }

    /// Returns the declaration of `T`, adding an empty one at the end when there is none.
    fn entry<T: Send + Sync + 'static>(&mut self) -> &mut Declared {
        let type_id = TypeId::of::<T>();
        let index = match self.declared.iter().position(|declared| declared.type_id == type_id) {
            Some(index) => index,
            None => {
                self.declared.push(Declared {
                    type_id,
                    name: type_name::<T>(),
                    load: None,
                    amends: Vec::new(),
                    finish: finish::<T>,
                });
                self.declared.len() - 1
            }
        };
        &mut self.declared[index]
    }
}

fn boxed<T: Send + Sync + 'static>(value: Option<T>) -> Option<Box<dyn Any + Send + Sync>> {
    value.map(|value| Box::new(value) as Box<dyn Any + Send + Sync>)
}

fn finish<T: Send + Sync + 'static>(name: &'static str, value: Box<dyn Any + Send + Sync>) -> Loaded {
    Loaded {
        name,
        value: Arc::from(value),
        descriptor: descriptor::<T>,
    }
}

fn descriptor<T: Send + Sync + 'static>(value: &Arc<dyn Any + Send + Sync>) -> Option<Descriptor> {
    let value = Arc::clone(value).downcast::<T>().ok()?;
    Some(Descriptor::instance(type_name::<T>(), value))
}

/// Every declared section, loaded and validated.
///
/// It is `Send + Sync` and shared by every worker. Look a section up with
/// [`Self::get`].
#[derive(Default)]
pub struct Config {
    /// Sections in the order they were declared.
    sections: Vec<Loaded>,
    index: HashMap<TypeId, usize>,
}

impl Config {
    /// Loads every declared section from `environment`.
    ///
    /// # Errors
    /// Returns every missing or invalid variable, across all sections, in one
    /// [`ConfigError`].
    pub fn load(sections: &Sections, environment: &Environment) -> Result<Self, ConfigError> {
        let mut problems = Vec::new();
        let mut config = Self::default();
        for declared in &sections.declared {
            let mut loader = Loader::new(environment, &config, declared.name, &mut problems);
            let Some(load) = &declared.load else {
                loader.whole_section_invalid("it is amended, but nothing declares it");
                continue;
            };
            let Some(mut value) = load(&mut loader) else {
                continue;
            };
            for amend in &declared.amends {
                amend(value.as_mut(), &mut loader);
            }
            let section = (declared.finish)(declared.name, value);
            config.index.insert(declared.type_id, config.sections.len());
            config.sections.push(section);
        }
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError { problems })
        }
    }

    /// Returns the loaded section `T`, or `None` when it wasn't declared.
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.section::<T>()?.value.downcast_ref()
    }

    /// Returns the loaded section `T` as a shared handle.
    pub fn shared<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        Arc::clone(&self.section::<T>()?.value).downcast().ok()
    }

    /// Returns whether section `T` was declared and loaded.
    #[inline]
    pub fn contains<T: Send + Sync + 'static>(&self) -> bool {
        self.index.contains_key(&TypeId::of::<T>())
    }

    /// Returns the loaded section `T` as a service handle, for [`crate::config()`].
    pub(crate) fn section_ref<T: Send + Sync + 'static>(&self) -> Result<ServiceRef<T>, Error> {
        self.shared::<T>().map(ServiceRef::shared).ok_or_else(|| {
            Error::internal(Undeclared {
                section: type_name::<T>(),
            })
        })
    }

    fn section<T: Send + Sync + 'static>(&self) -> Option<&Loaded> {
        self.index.get(&TypeId::of::<T>()).map(|&index| &self.sections[index])
    }

    /// Describes each section as an instance binding, in declaration order.
    pub(crate) fn descriptors(&self) -> impl Iterator<Item = Descriptor> + '_ {
        self.sections
            .iter()
            .filter_map(|section| (section.descriptor)(&section.value))
    }
}

impl fmt::Debug for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_set()
            .entries(self.sections.iter().map(|section| section.name))
            .finish()
    }
}

/// Support for `#[derive(Section)]`, reached through `kavi::__private::config`.
pub(crate) mod generated {
    use super::Loader;

    /// Loads a `#[section(with = ..)]` field, reporting a `None` that recorded no problem.
    pub fn with<T>(
        loader: &mut Loader<'_>,
        field: &'static str,
        load: impl FnOnce(&mut Loader<'_>) -> Option<T>,
    ) -> Option<T> {
        let before = loader.recorded();
        let value = load(loader);
        if value.is_none() && loader.recorded() == before {
            loader.whole_section_invalid(format!("`{field}` couldn't be loaded"));
        }
        value
    }
}

/// A section read through [`crate::config()`] that wasn't declared.
#[derive(Debug, thiserror::Error)]
#[error("the config section `{section}` wasn't declared")]
struct Undeclared {
    section: &'static str,
}

/// Every problem found while loading configuration.
#[derive(Clone, Debug)]
pub struct ConfigError {
    problems: Vec<Problem>,
}

impl ConfigError {
    /// Returns each problem in the order sections and fields were declared.
    #[inline]
    pub fn problems(&self) -> &[Problem] {
        &self.problems
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.problems.len();
        write!(
            formatter,
            "the configuration has {count} problem{}:",
            if count == 1 { "" } else { "s" }
        )?;
        for problem in &self.problems {
            write!(formatter, "\n  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

/// One missing or invalid variable.
#[derive(Clone, Debug)]
pub struct Problem {
    section: &'static str,
    variable: Option<Cow<'static, str>>,
    /// The variables tried after [`Self::variable`] for a missing value.
    fallbacks: Vec<Cow<'static, str>>,
    kind: ProblemKind,
}

impl Problem {
    /// Returns the type name of the section the variable belongs to.
    #[inline]
    pub fn section(&self) -> &'static str {
        self.section
    }

    /// Returns the environment variable, or `None` when the problem is with
    /// the whole section, such as a computed section that couldn't be built.
    #[inline]
    pub fn variable(&self) -> Option<&str> {
        self.variable.as_deref()
    }

    /// Returns what is wrong with the variable.
    #[inline]
    pub fn kind(&self) -> &ProblemKind {
        &self.kind
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            section,
            variable,
            fallbacks,
            kind,
        } = self;
        let Some(variable) = variable else {
            return match kind {
                ProblemKind::Invalid(reason) | ProblemKind::InvalidDefault(reason) => {
                    write!(formatter, "`{section}` is invalid: {reason}")
                }
                ProblemKind::Missing => write!(formatter, "`{section}` is missing"),
            };
        };
        match kind {
            ProblemKind::Missing if fallbacks.is_empty() => {
                write!(formatter, "`{variable}` is not set (needed by `{section}`)")
            }
            ProblemKind::Missing => {
                write!(formatter, "`{variable}` (or ")?;
                for (index, fallback) in fallbacks.iter().enumerate() {
                    let separator = if index == 0 { "" } else { " or " };
                    write!(formatter, "{separator}`{fallback}`")?;
                }
                write!(formatter, ") is not set (needed by `{section}`)")
            }
            ProblemKind::Invalid(reason) => write!(formatter, "`{variable}` is invalid: {reason} (in `{section}`)"),
            ProblemKind::InvalidDefault(reason) => {
                write!(
                    formatter,
                    "the default for `{variable}` is invalid: {reason} (in `{section}`)"
                )
            }
        }
    }
}

/// What is wrong with one variable.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ProblemKind {
    /// The variable is unset, and the field has no default.
    Missing,
    /// The variable is set, but its value isn't valid for the field.
    Invalid(ValueError),
    /// The variable is unset, and the field's default isn't valid for it.
    InvalidDefault(ValueError),
}
