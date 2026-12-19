//! The framework's functions, filters, and globals in every template.

use std::borrow::Cow;

use minijinja::{
    Environment, Error, ErrorKind,
    value::{Kwargs, Rest, Value, ValueKind},
};

use super::{attributes, config::Views, dates};
use crate::{
    context,
    routing::{ArgValues, RouteArg},
};

/// The names of the framework's functions, to explain an error when view
/// data with the same name hides one.
pub(crate) const FUNCTIONS: &[&str] = &[
    "url",
    "action",
    "attributes",
    "csp_nonce",
    "head",
    #[cfg(feature = "session")]
    "csrf_token",
    #[cfg(feature = "session")]
    "csrf_field",
    #[cfg(feature = "session")]
    "session",
    #[cfg(feature = "session")]
    "old",
    #[cfg(feature = "session")]
    "error",
];

pub(crate) fn register(environment: &mut Environment<'static>, views: &Views) {
    environment.add_global("app_name", views.app_name.clone());
    environment.add_global("app_url", views.app_url.trim_end_matches('/').to_owned());

    environment.add_filter("js", |value: Value| -> Result<Value, Error> {
        super::js(&value)
            .map(|script| Value::from_safe_string(script.into_string()))
            .map_err(|error| helper_error(&error))
    });
    environment.add_filter("date", dates::date);
    environment.add_filter("for_humans", |value: &Value| dates::for_humans(value, false));
    environment.add_filter("compact_for_humans", |value: &Value| dates::for_humans(value, true));

    let app_url = views.app_url.trim_end_matches('/').to_owned();
    environment.add_function("url", move |path: &str| url(&app_url, path));
    environment.add_function("action", action);
    environment.add_function("attributes", attributes::attributes);
    environment.add_function("csp_nonce", || super::csp_nonce().unwrap_or_default());
    environment.add_function("head", head);

    #[cfg(feature = "session")]
    session::register(environment);
}

/// `head()`: the page's head metadata as tags, for a layout's `<head>`.
fn head() -> Result<Value, Error> {
    let context = context::current().map_err(|error| helper_error(&error))?;
    crate::view::head::render_in(&context)
        .map(Value::from_safe_string)
        .map_err(|error| helper_error(&error))
}

/// `url("/about")`: an absolute URL for a path, on the current request's
/// origin, or on `APP_URL` outside a request.
fn url(app_url: &str, path: &str) -> String {
    let origin = context::current()
        .ok()
        .and_then(|context| {
            context
                .request()
                .and_then(context::RequestInfo::origin)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| app_url.to_owned());
    crate::routing::url::join_origin(&origin, path)
}

/// `action("posts::show", post, page=2)`: an absolute URL to the route whose
/// controller's path ends with the name. Positional values fill its
/// parameters in order, and named values fill parameters by name or become
/// the query string.
fn action(name: &str, args: Rest<Value>, options: Kwargs) -> Result<String, Error> {
    let positional = args
        .iter()
        .map(|value| Box::new(Param(value.clone())) as Box<dyn RouteArg>)
        .collect();
    let mut named = Vec::new();
    for key in options.args() {
        let value: Value = options.get(key)?;
        named.push((key.to_owned(), Box::new(Param(value)) as Box<dyn RouteArg>));
    }
    crate::routing::url::action(name, ArgValues::from_parts(positional, named))
        .map(|uri| uri.to_string())
        .map_err(|error| helper_error(&error))
}

/// A template value filling a route parameter. A map, such as a model, fills
/// it with the field the placeholder names, or with its `id`.
struct Param(Value);

impl RouteArg for Param {
    fn to_route_arg(&self) -> Cow<'_, str> {
        text(&self.0)
    }

    fn __to_route_field(&self, field: Option<&str>) -> Result<Cow<'_, str>, String> {
        if self.0.kind() != ValueKind::Map {
            return Ok(text(&self.0));
        }
        let field = field.unwrap_or("id");
        match self.0.get_attr(field) {
            Ok(value) if !value.is_undefined() => Ok(Cow::Owned(text(&value).into_owned())),
            _ => Err(format!("the value has no `{field}` field")),
        }
    }
}

fn text(value: &Value) -> Cow<'_, str> {
    match value.kind() {
        ValueKind::Undefined | ValueKind::None => Cow::Borrowed(""),
        _ => value
            .as_str()
            .map_or_else(|| Cow::Owned(value.to_string()), Cow::Borrowed),
    }
}

pub(crate) fn helper_error(error: &crate::Error) -> Error {
    let mut message = error.to_string();
    if let Some(source) = error.source() {
        let source = source.to_string();
        if source != message {
            message = format!("{message}: {source}");
        }
    }
    Error::new(ErrorKind::InvalidOperation, message)
}

#[cfg(feature = "session")]
mod session {
    use std::sync::Arc;

    use minijinja::{
        Environment, Error, ErrorKind,
        value::{Enumerator, Kwargs, Object, ObjectRepr, Serde, Value},
    };

    use crate::{
        http::{Html, session::Session},
        validation::Errors,
    };

    pub(super) fn register(environment: &mut Environment<'static>) {
        environment.add_function("csrf_token", || needed("csrf_token").map(|session| session.token()));
        environment.add_function("csrf_field", || {
            let token = needed("csrf_field")?.token();
            let field = format!(
                r#"<input type="hidden" name="_token" value="{}" autocomplete="off">"#,
                Html::escape(&token)
            );
            Ok::<_, Error>(Value::from_safe_string(field))
        });
        environment.add_function("session", |name: &str| -> Result<Value, Error> {
            Ok(needed("session")?
                .get::<serde_json::Value>(name)
                .map_or_else(|| Value::from(()), |value| Value::from(Serde(value))))
        });
        environment.add_function("old", |name: &str, default: Option<Value>| {
            Session::current()
                .and_then(|session| session.old::<serde_json::Value>(name))
                .map_or_else(
                    || default.unwrap_or_else(|| Value::from(())),
                    |value| Value::from(Serde(value)),
                )
        });
        environment.add_function("error", error);
    }

    /// `error("email")`: the field's first message, or nothing. Fields are
    /// named with dots, and `error("email", form="login")` reads the `login`
    /// form's errors.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "MiniJinja passes keyword arguments by value"
    )]
    fn error(field: &str, options: Kwargs) -> Result<Value, Error> {
        let form: Option<&str> = options.get("form")?;
        options.assert_all_used()?;
        let Some(session) = Session::current() else {
            return Ok(Value::from(()));
        };
        let errors = match form {
            Some(form) => session.errors().form(form),
            None => session.errors(),
        };
        Ok(errors.first(field).map_or_else(|| Value::from(()), Value::from))
    }

    fn needed(helper: &str) -> Result<Session, Error> {
        Session::current().ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidOperation,
                format!("`{helper}()` needs a session: use it in routes that start one, such as the `web` group"),
            )
        })
    }

    /// The `errors` and `form_errors` a template reads, from the session's
    /// flashed errors, or empty without a session.
    pub(crate) fn context() -> Value {
        let errors = Session::current().map(|session| session.errors()).unwrap_or_default();
        Value::from_pairs([
            ("errors", Value::from_object(FieldErrors(errors.clone()))),
            ("form_errors", Value::from_object(FormErrors(errors))),
        ])
    }

    /// One form's errors by field. A field without errors is an empty list,
    /// so `{% for message in errors.email %}` needs no guard, while
    /// `{% if errors %}` and `|items` reflect only what failed.
    #[derive(Debug)]
    struct FieldErrors(Errors);

    impl Object for FieldErrors {
        fn repr(self: &Arc<Self>) -> ObjectRepr {
            ObjectRepr::Map
        }

        fn is_true(self: &Arc<Self>) -> bool {
            !self.0.is_empty()
        }

        fn enumerator_len(self: &Arc<Self>) -> Option<usize> {
            Some(self.0.fields().count())
        }

        fn enumerate(self: &Arc<Self>) -> Enumerator {
            Enumerator::Values(self.0.fields().map(|(field, _)| Value::from(field)).collect())
        }

        fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
            let messages = self.0.get(key.as_str()?);
            Some(messages.iter().map(|message| Value::from(message.as_str())).collect())
        }
    }

    /// Every form's errors by form name, as in `form_errors.login.email`.
    #[derive(Debug)]
    struct FormErrors(Errors);

    impl Object for FormErrors {
        fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
            Some(Value::from_object(FieldErrors(self.0.form(key.as_str()?))))
        }
    }
}

/// The values every template reads from the request, such as the flashed
/// validation errors.
pub(crate) fn request_context() -> Value {
    #[cfg(feature = "session")]
    {
        session::context()
    }
    #[cfg(not(feature = "session"))]
    {
        Value::from(())
    }
}
