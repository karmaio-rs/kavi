//! Loading one section field; used by `#[derive(Section)]`.

use std::borrow::Cow;

use super::{Config, Environment, FromEnv, Problem, ProblemKind, Secret, ValueError, environment::Lookup};

/// How one field is read: its variable, default, and list separator.
#[derive(Clone, Debug)]
pub struct FieldSpec {
    /// The environment variable.
    pub variable: Cow<'static, str>,
    /// Variables read in order when [`variable`](Self::variable) is unset,
    /// such as an older name for the same setting.
    pub fallbacks: Vec<Cow<'static, str>>,
    /// The text used when the variable is unset.
    pub default: Option<&'static str>,
    /// The separator for list fields; `,` when not given.
    pub separator: Option<&'static str>,
}

impl FieldSpec {
    /// Reads `variable`, with no default and the `,` list separator.
    #[inline]
    pub const fn new(variable: &'static str) -> Self {
        Self {
            variable: Cow::Borrowed(variable),
            fallbacks: Vec::new(),
            default: None,
            separator: None,
        }
    }

    /// Reads a variable whose name is built at runtime, such as one per named connection.
    #[inline]
    pub fn named(variable: impl Into<String>) -> Self {
        Self {
            variable: Cow::Owned(variable.into()),
            fallbacks: Vec::new(),
            default: None,
            separator: None,
        }
    }

    /// Reads `variable` when the variables before it are unset.
    ///
    /// The first variable that is set is used. When none is, the default
    /// applies, and a missing-variable report names them all.
    #[must_use]
    pub fn fallback(mut self, variable: impl Into<Cow<'static, str>>) -> Self {
        self.fallbacks.push(variable.into());
        self
    }

    /// Uses `default` when the variable is unset. It is parsed like the variable would be.
    #[inline]
    #[must_use]
    pub const fn default(mut self, default: &'static str) -> Self {
        self.default = Some(default);
        self
    }

    /// Splits list fields on `separator` instead of `,`.
    ///
    /// # Panics
    /// Panics when `separator` is empty.
    #[inline]
    #[must_use]
    pub const fn separator(mut self, separator: &'static str) -> Self {
        assert!(!separator.is_empty(), "a list separator cannot be empty");
        self.separator = Some(separator);
        self
    }
}

/// The text a field is parsed from, and where it came from.
pub enum Source<'a> {
    /// The variable is unset and the field has no default.
    Missing,
    /// The variable's value.
    Variable(&'a str),
    /// The field's default.
    Default(&'a str),
}

/// A type a section field can have.
///
/// Implemented for every [`FromEnv`] type and a `Vec` of one, and for
/// `Option` and [`Secret`] around any field type, such as
/// `Option<Secret<String>>` or `Option<Vec<u16>>`.
pub trait Field: Sized {
    /// Builds the field's value from its source.
    ///
    /// # Errors
    /// Returns why the source isn't a valid value.
    fn load(source: Source<'_>, spec: &FieldSpec) -> Result<Self, ProblemKind>;
}

impl<T: FromEnv> Field for T {
    fn load(source: Source<'_>, _: &FieldSpec) -> Result<Self, ProblemKind> {
        parse(source, T::from_env)
    }
}

/// An unset variable, or one set to blank text, is `None`. Any other value is
/// loaded as `T`.
impl<T: Field> Field for Option<T> {
    fn load(source: Source<'_>, spec: &FieldSpec) -> Result<Self, ProblemKind> {
        match source {
            Source::Missing => Ok(None),
            Source::Variable(text) | Source::Default(text) if text.trim().is_empty() => Ok(None),
            source => T::load(source, spec).map(Some),
        }
    }
}

/// Splits the text on the separator and parses each trimmed item. Empty items,
/// such as after a trailing separator, are left out, so an empty value is an
/// empty list.
impl<T: FromEnv> Field for Vec<T> {
    fn load(source: Source<'_>, spec: &FieldSpec) -> Result<Self, ProblemKind> {
        let separator = spec.separator.unwrap_or(",");
        parse(source, |text| {
            text.split(separator)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .enumerate()
                .map(|(index, item)| {
                    T::from_env(item)
                        .map_err(|error| ValueError::new(format!("item {} is invalid: {error}", index + 1)))
                })
                .collect()
        })
    }
}

impl<T: Field> Field for Secret<T> {
    #[inline]
    fn load(source: Source<'_>, spec: &FieldSpec) -> Result<Self, ProblemKind> {
        T::load(source, spec).map(Secret::new)
    }
}

fn parse<T>(source: Source<'_>, parse: impl FnOnce(&str) -> Result<T, ValueError>) -> Result<T, ProblemKind> {
    match source {
        Source::Missing => Err(ProblemKind::Missing),
        Source::Variable(text) => parse(text).map_err(ProblemKind::Invalid),
        Source::Default(text) => parse(text).map_err(ProblemKind::InvalidDefault),
    }
}

/// Collects every field's problem while one section loads.
pub struct Loader<'a> {
    environment: &'a Environment,
    /// The sections loaded earlier in this pass.
    config: &'a Config,
    section: &'static str,
    problems: &'a mut Vec<Problem>,
}

impl<'a> Loader<'a> {
    pub(crate) fn new(
        environment: &'a Environment,
        config: &'a Config,
        section: &'static str,
        problems: &'a mut Vec<Problem>,
    ) -> Self {
        Self {
            environment,
            config,
            section,
            problems,
        }
    }

    /// Loads one field, recording its problem and returning `None` when it fails.
    pub fn field<T: Field>(&mut self, spec: FieldSpec) -> Option<T> {
        let environment = self.environment;
        let found = std::iter::once(&spec.variable)
            .chain(&spec.fallbacks)
            .find_map(|variable| match environment.lookup(variable) {
                Lookup::Missing => None,
                lookup => Some((variable.clone(), lookup)),
            });
        let (variable, source) = match found {
            Some((variable, Lookup::Text(text))) => (variable, Source::Variable(text)),
            Some((variable, _)) => {
                self.record(
                    variable,
                    ProblemKind::Invalid(ValueError::new("the value isn't valid UTF-8")),
                );
                return None;
            }
            None => (
                spec.variable.clone(),
                spec.default.map_or(Source::Missing, Source::Default),
            ),
        };
        match T::load(source, &spec) {
            Ok(value) => Some(value),
            Err(kind) => {
                self.problems.push(Problem {
                    section: self.section,
                    fallbacks: if matches!(kind, ProblemKind::Missing) {
                        spec.fallbacks
                    } else {
                        Vec::new()
                    },
                    variable: Some(variable),
                    kind,
                });
                None
            }
        }
    }

    /// Returns section `T` when it was declared before the one loading and loaded without problems.
    ///
    /// Sections load in the order they are first declared, and the
    /// framework's sections, such as [`AppConfig`](super::AppConfig), are
    /// always declared first. `None` records nothing: a section that failed
    /// has reported its own problems.
    #[inline]
    pub fn section<T: Send + Sync + 'static>(&self) -> Option<&'a T> {
        self.config.get::<T>()
    }

    /// Returns the environment sections are loaded from.
    #[inline]
    pub fn environment(&self) -> &'a Environment {
        self.environment
    }

    /// Records that `variable` is invalid, for a computed section's own checks.
    pub fn invalid(&mut self, variable: impl Into<Cow<'static, str>>, reason: impl Into<Cow<'static, str>>) {
        self.record(variable.into(), ProblemKind::Invalid(ValueError::new(reason)));
    }

    /// Records that `variable` is required but unset, for a computed section's own checks.
    pub fn missing(&mut self, variable: impl Into<Cow<'static, str>>) {
        self.record(variable.into(), ProblemKind::Missing);
    }

    /// Records that the whole section is invalid, rather than one variable.
    pub(crate) fn whole_section_invalid(&mut self, reason: impl Into<Cow<'static, str>>) {
        self.problems.push(Problem {
            section: self.section,
            variable: None,
            fallbacks: Vec::new(),
            kind: ProblemKind::Invalid(ValueError::new(reason)),
        });
    }

    /// Returns how many problems the whole pass has recorded so far.
    pub(crate) fn recorded(&self) -> usize {
        self.problems.len()
    }

    fn record(&mut self, variable: Cow<'static, str>, kind: ProblemKind) {
        self.problems.push(Problem {
            section: self.section,
            variable: Some(variable),
            fallbacks: Vec::new(),
            kind,
        });
    }
}
