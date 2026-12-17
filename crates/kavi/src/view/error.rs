//! Template errors located at a file and line.

use std::{fmt, path::Path, path::PathBuf};

use std::collections::BTreeMap;

use minijinja::ErrorKind;

use super::{data::ViewData, finder::Finder, helpers};

/// An error in a template, at a file and line.
///
/// A view that fails to render responds with a `500` whose source is this
/// error. The message names the template's file and line, and
/// [`TemplateError::excerpt`] shows the lines around it.
#[derive(Debug)]
pub struct TemplateError {
    message: String,
    path: PathBuf,
    line: Option<usize>,
    contents: Option<Box<str>>,
    source: Option<minijinja::Error>,
}

impl TemplateError {
    /// Returns what went wrong.
    #[inline]
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the template's file, or the path it was embedded from.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the line, counting from one, or `None` when it's unknown.
    #[inline]
    #[must_use]
    pub fn line(&self) -> Option<usize> {
        self.line
    }

    /// Returns the template's lines around the error's line, each with its
    /// number, or `None` without a line or the template's source.
    #[must_use]
    pub fn excerpt(&self, context: usize) -> Option<Vec<(usize, &str)>> {
        let line = self.line?;
        let contents = self.contents.as_deref()?;
        let first = line.saturating_sub(context).max(1);
        Some(
            contents
                .lines()
                .enumerate()
                .map(|(index, text)| (index + 1, text))
                .skip(first - 1)
                .take(line + context + 1 - first)
                .collect(),
        )
    }
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (in `{}`", self.message, self.path.display())?;
        if let Some(line) = self.line {
            write!(f, " at line {line}")?;
        }
        f.write_str(")")
    }
}

impl std::error::Error for TemplateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // The template error repeats the message, so only its own cause matters...
        self.source.as_ref().and_then(std::error::Error::source)
    }
}

/// What a failed render knows about where it failed.
pub(crate) struct Failure<'a> {
    pub(crate) name: &'a str,
    pub(crate) finder: &'a Finder,
    pub(crate) data: &'a ViewData,
    pub(crate) shared: [&'a BTreeMap<String, minijinja::Value>; 2],
}

impl Failure<'_> {
    /// Locates a MiniJinja error at the template it happened in.
    pub(crate) fn locate(&self, error: minijinja::Error) -> TemplateError {
        let message = match self.hidden_helpers(&error).as_slice() {
            [] => match error.detail() {
                Some(detail) => format!("{}: {detail}", error.kind()),
                None => error.kind().to_string(),
            },
            [name] => format!("`{name}` is view data here, which hides the `{name}()` helper; rename the data"),
            names => {
                let names: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
                format!(
                    "{} are view data here, which hide the helpers with those names; rename the data",
                    names.join(", ")
                )
            }
        };
        let name = error.name().unwrap_or(self.name);
        let file = self.finder.find(name).ok();
        let path = file
            .as_ref()
            .map_or_else(|| PathBuf::from(name), |file| file.path.clone());
        let contents = error.template_source().map(Box::from).or_else(|| {
            file.and_then(|file| file.contents().ok())
                .map(|contents| contents.into_owned().into_boxed_str())
        });
        TemplateError {
            message,
            path,
            line: error.line(),
            contents,
            source: Some(error),
        }
    }

    /// The framework helpers that view data with the same names hides.
    fn hidden_helpers(&self, error: &minijinja::Error) -> Vec<&'static str> {
        let not_callable = error.kind() == ErrorKind::InvalidOperation
            && error.detail().is_some_and(|detail| detail.contains("not callable"));
        if !not_callable {
            return Vec::new();
        }
        helpers::FUNCTIONS
            .iter()
            .copied()
            .filter(|name| self.data.contains(name) || self.shared.iter().any(|shared| shared.contains_key(*name)))
            .collect()
    }
}
