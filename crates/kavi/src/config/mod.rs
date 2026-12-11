//! Typed configuration sections loaded from the environment.
//!
//! A section is a struct that derives [`Section`], with an `#[env(..)]`
//! attribute naming the variable behind each field:
//!
//! ```rust
//! use std::time::Duration;
//! use kavi::config::{Config, Environment, Secret, Section, Sections};
//!
//! #[derive(Debug, Section)]
//! pub struct StripeConfig {
//!     #[env("STRIPE_KEY")]
//!     pub key: Secret<String>,
//!     #[env("STRIPE_TIMEOUT", default = "10s")]
//!     pub timeout: Duration,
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
//! assert_eq!(stripe.timeout, Duration::from_secs(10));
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

mod environment;
mod field;
mod secret;
mod value;

use std::{
    any::{Any, TypeId, type_name},
    collections::HashMap,
    fmt,
    sync::Arc,
};

use crate::{
    Error, context,
    services::{Descriptor, ServiceRef},
};

pub use environment::Environment;
pub use field::{Field, FieldSpec, Loader, Source};
pub use kavi_macros::Section;
pub use secret::Secret;
pub use value::{FromEnv, ValueError};

/// Returns the loaded section `T` through the current unit of work.
///
/// Also available as `kavi::config::<T>()`. Prefer injecting `&T` into a
/// controller or factory, which is checked when the application is built; use
/// this where a parameter can't reach, such as in a model method or a helper.
///
/// ```rust
/// # use kavi::{Error, config::Section};
/// #[derive(Section)]
/// struct MailConfig {
///     #[env("MAIL_FROM")]
///     from: String,
/// }
///
/// fn sender() -> Result<String, Error> {
///     Ok(kavi::config::<MailConfig>()?.from.clone())
/// }
/// ```
///
/// # Errors
/// Returns an error outside every unit of work, or when section `T` wasn't
/// declared.
pub fn section<T: Section>() -> Result<ServiceRef<T>, Error> {
    context::current()?.app().services.built::<T>()
}

/// A group of related settings loaded from environment variables.
///
/// Derive it with `#[derive(Section)]`. Each field takes
/// `#[env("VARIABLE")]`, optionally with `default = "text"` used when the
/// variable is unset, and `separator = ";"` for `Vec` fields, which split on
/// `,` otherwise. The default text is parsed exactly like the variable would
/// be. `#[section(crate = "framework_alias")]` supports a renamed Kavi crate.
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
#[derive(Default)]
pub struct Sections {
    declared: Vec<Declared>,
}

struct Declared {
    type_id: TypeId,
    load: fn(&Environment, &mut Vec<Problem>) -> Option<Loaded>,
}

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
    pub fn add<T: Section>(&mut self) -> &mut Self {
        let type_id = TypeId::of::<T>();
        if self.declared.iter().all(|declared| declared.type_id != type_id) {
            self.declared.push(Declared {
                type_id,
                load: load::<T>,
            });
        }
        self
    }
}

fn load<T: Section>(environment: &Environment, problems: &mut Vec<Problem>) -> Option<Loaded> {
    let name = type_name::<T>();
    let section = T::load(&mut Loader::new(environment, name, problems))?;
    Some(Loaded {
        name,
        value: Arc::new(section),
        descriptor: descriptor::<T>,
    })
}

fn descriptor<T: Section>(value: &Arc<dyn Any + Send + Sync>) -> Option<Descriptor> {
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
            if let Some(section) = (declared.load)(environment, &mut problems) {
                config.index.insert(declared.type_id, config.sections.len());
                config.sections.push(section);
            }
        }
        if problems.is_empty() {
            Ok(config)
        } else {
            Err(ConfigError { problems })
        }
    }

    /// Returns the loaded section `T`, or `None` when it wasn't declared.
    pub fn get<T: Section>(&self) -> Option<&T> {
        self.section::<T>()?.value.downcast_ref()
    }

    /// Returns the loaded section `T` as a shared handle.
    pub fn shared<T: Section>(&self) -> Option<Arc<T>> {
        Arc::clone(&self.section::<T>()?.value).downcast().ok()
    }

    /// Returns whether section `T` was declared and loaded.
    #[inline]
    pub fn contains<T: Section>(&self) -> bool {
        self.index.contains_key(&TypeId::of::<T>())
    }

    fn section<T: Section>(&self) -> Option<&Loaded> {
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
    variable: &'static str,
    kind: ProblemKind,
}

impl Problem {
    /// Returns the type name of the section the variable belongs to.
    #[inline]
    pub fn section(&self) -> &'static str {
        self.section
    }

    /// Returns the environment variable.
    #[inline]
    pub fn variable(&self) -> &'static str {
        self.variable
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
            kind,
        } = self;
        match kind {
            ProblemKind::Missing => write!(formatter, "`{variable}` is not set (needed by `{section}`)"),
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
pub enum ProblemKind {
    /// The variable is unset, and the field has no default.
    Missing,
    /// The variable is set, but its value isn't valid for the field.
    Invalid(ValueError),
    /// The variable is unset, and the field's default isn't valid for it.
    InvalidDefault(ValueError),
}
