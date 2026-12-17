//! Each worker's template environments, built once from the shared view
//! configuration.

use std::{cell::OnceCell, fmt, sync::Arc};

use minijinja::{AutoEscape, Environment, Error, ErrorKind, Output, State, TemplateSource, UndefinedBehavior, Value};

use super::{attributes::Attributes, config::Views, finder::Finder, helpers};
use crate::{http::html::push_escaped, services::ServiceRef};

/// What a render produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    /// HTML, with values escaped.
    Html,
    /// Plain text, with values displayed as they are.
    PlainText,
}

/// A worker's template environments: one escaping HTML, and one for plain
/// text, built the first time a view renders as text.
pub(crate) struct Environments {
    views: ServiceRef<Views>,
    html: Environment<'static>,
    text: OnceCell<Environment<'static>>,
}

impl Environments {
    pub(crate) fn new(views: ServiceRef<Views>) -> Self {
        let html = build(&views, Format::Html);
        Self {
            views,
            html,
            text: OnceCell::new(),
        }
    }

    /// Returns the environment for `format`.
    pub(crate) fn get(&self, format: Format) -> &Environment<'static> {
        match format {
            Format::Html => &self.html,
            Format::PlainText => self.text.get_or_init(|| build(&self.views, Format::PlainText)),
        }
    }

    /// Returns the shared view configuration.
    #[inline]
    pub(crate) fn views(&self) -> &Views {
        &self.views
    }
}

impl fmt::Debug for Environments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Environments")
            .field("views", &*self.views)
            .finish_non_exhaustive()
    }
}

fn build(views: &Views, format: Format) -> Environment<'static> {
    let mut environment = Environment::new();
    environment.set_debug(views.debug);

    let finder = Arc::clone(&views.finder);
    environment.set_loader(move |name| load(&finder, name));
    // Edited templates show on the next render while debugging; otherwise each
    // template is read once and kept...
    environment.set_auto_reload(views.debug);

    let escape = match format {
        Format::Html => AutoEscape::Html,
        Format::PlainText => AutoEscape::None,
    };
    environment.set_auto_escape_callback(move |_| escape.clone());
    environment.set_formatter(format_value);
    environment.set_undefined_behavior(UndefinedBehavior::SemiStrict);

    environment.add_filter("escape", escape_filter);
    environment.add_filter("e", escape_filter);
    helpers::register(&mut environment, views);

    for configure in &views.hooks {
        configure(&mut environment);
    }
    environment
}

/// Loads a template by view name, with a check that notices an edit to a file
/// on disk.
fn load(finder: &Arc<Finder>, name: &str) -> Result<Option<TemplateSource>, Error> {
    let file = finder
        .find(name)
        .map_err(|error| Error::new(ErrorKind::TemplateNotFound, error.to_string()))?;
    let stamp = file.stamp();
    let contents = file.contents().map_err(|error| {
        Error::new(
            ErrorKind::InvalidOperation,
            format!("the view `{name}` can't be read from `{}`", file.path.display()),
        )
        .with_source(error)
    })?;
    // The name is looked up again, so a vendor override added since, or a
    // file that moves between sources, is noticed as well as an edit.
    let path = file.path;
    let finder = Arc::clone(finder);
    let name = name.to_owned();
    let source = TemplateSource::new(contents).with_uptodate_check(move || {
        finder
            .find(&name)
            .is_ok_and(|found| found.path == path && found.stamp() == stamp)
    });
    Ok(Some(source))
}

/// Displays a value: `None` as nothing, booleans as `true` or `false`, and
/// text escaped without escaping slashes.
fn format_value(output: &mut Output<'_>, state: &mut State<'_, '_>, value: &Value) -> Result<(), Error> {
    if value.is_none() {
        return Ok(());
    }
    if let Some(attributes) = value.downcast_object_ref::<Attributes>() {
        // Attributes escape each value themselves...
        return Ok(output.write_str(&attributes.markup())?);
    }
    if value.kind() == minijinja::value::ValueKind::Bool {
        return Ok(output.write_str(if value.is_true() { "true" } else { "false" })?);
    }
    if *state.auto_escape() != AutoEscape::Html || value.is_safe() || value.is_undefined() {
        return minijinja::escape_formatter(output, state, value);
    }
    // Lists, maps, and numbers display as text and escape as strings do.
    let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
    let mut escaped = String::with_capacity(text.len());
    push_escaped(&mut escaped, &text);
    Ok(output.write_str(&escaped)?)
}

/// `escape` and `e`, escaping as displayed values are.
fn escape_filter(value: &Value) -> Result<Value, Error> {
    if value.is_safe() {
        return Ok(value.clone());
    }
    if let Some(attributes) = value.downcast_object_ref::<Attributes>() {
        return Ok(Value::from_safe_string(attributes.markup()));
    }
    if value.is_undefined() {
        return Err(Error::from(ErrorKind::UndefinedError));
    }
    let text = if value.is_none() {
        String::new()
    } else {
        value.to_string()
    };
    let mut escaped = String::with_capacity(text.len());
    push_escaped(&mut escaped, &text);
    Ok(Value::from_safe_string(escaped))
}
