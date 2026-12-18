use std::{collections::HashMap, ffi::OsString, fmt};

/// The variables configuration sections are loaded from.
///
/// [`Self::process`] snapshots the process environment, which is what an
/// application uses by default. Tests build one explicitly with
/// [`Self::empty`] and [`Self::set`], or start from the process environment
/// and override a few variables.
///
/// Values are often secrets, so `Debug` shows only the variables' names.
#[derive(Clone, Default)]
pub struct Environment {
    variables: HashMap<String, Variable>,
}

#[derive(Clone, Debug)]
enum Variable {
    Text(String),
    /// A variable that is set to bytes that aren't valid UTF-8.
    Invalid,
}

/// A variable's value as a section sees it.
pub(crate) enum Lookup<'a> {
    Missing,
    Text(&'a str),
    NotUnicode,
}

impl Environment {
    /// Snapshots the variables of the current process.
    ///
    /// Variables whose names aren't valid UTF-8 are skipped. Variables whose
    /// values aren't valid UTF-8 are kept, and a section that reads one
    /// reports it as invalid.
    pub fn process() -> Self {
        let variables = std::env::vars_os()
            .filter_map(|(name, value)| {
                let name = name.into_string().ok()?;
                Some((name, Variable::from(value)))
            })
            .collect();
        Self { variables }
    }

    /// Creates an environment without variables.
    #[inline]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Sets a variable, replacing an earlier value.
    #[must_use]
    pub fn set(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.variables.insert(name.into(), Variable::Text(value.into()));
        self
    }

    /// Removes a variable.
    #[must_use]
    pub fn unset(mut self, name: &str) -> Self {
        self.variables.remove(name);
        self
    }

    /// Returns a variable's value, or `None` when it is unset or isn't valid UTF-8.
    pub fn get(&self, name: &str) -> Option<&str> {
        match self.lookup(name) {
            Lookup::Text(value) => Some(value),
            Lookup::Missing | Lookup::NotUnicode => None,
        }
    }

    pub(crate) fn lookup(&self, name: &str) -> Lookup<'_> {
        match self.variables.get(name) {
            None => Lookup::Missing,
            Some(Variable::Text(value)) => Lookup::Text(value),
            Some(Variable::Invalid) => Lookup::NotUnicode,
        }
    }
}

impl fmt::Debug for Environment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<&str> = self.variables.keys().map(String::as_str).collect();
        names.sort_unstable();
        formatter
            .debug_struct("Environment")
            .field("variables", &names)
            .finish_non_exhaustive()
    }
}

impl From<OsString> for Variable {
    fn from(value: OsString) -> Self {
        value.into_string().map_or(Self::Invalid, Self::Text)
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Environment {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        Self {
            variables: iter
                .into_iter()
                .map(|(name, value)| (name.into(), Variable::Text(value.into())))
                .collect(),
        }
    }
}
