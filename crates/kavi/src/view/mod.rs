//! Views: HTML pages rendered from templates, apart from the controllers that
//! gather the data a page displays.
//!
//! Templates live under `resources/views` and use Jinja's syntax, rendered by
//! [MiniJinja](https://docs.rs/minijinja). A view's name uses dots for
//! directories, so `users.index` is `resources/views/users/index.html`, and
//! templates refer to each other the same way, as in
//! `{% extends "layouts.app" %}`. Every value a template displays is
//! HTML-escaped.
//!
//! A struct deriving [`View`](macro@View) is a view of its own, named once
//! beside the data it displays. The compiler checks that every controller
//! returning it supplies each of its fields; that the template uses only
//! those fields is checked when it renders, since templates aren't compiled
//! with the application.
//!
//! ```rust
//! use kavi::view::View;
//! use serde::Serialize;
//!
//! #[derive(Serialize, View)]
//! #[view("users.index")]
//! pub struct UsersIndex {
//!     title: &'static str,
//!     users: Vec<String>,
//! }
//!
//! #[kavi::dispatch::controller]
//! async fn index(_request: &mut kavi::http::Request) -> UsersIndex {
//!     UsersIndex { title: "Users", users: vec!["Taylor".into()] }
//! }
//! ```
//!
//! Through [`IntoView`], a typed view renders part of its page, as in
//! `UsersIndex { .. }.fragment("results")`, and like any response it takes
//! another status with [`ResponseExt::with_status`](crate::http::ResponseExt::with_status).
//! Values are serialized for the template, so a value it computes, such as a
//! display name, is a field of its own rather than a method.
//!
//! For a quick page, [`view`] takes a name and any data, such as what
//! [`data!`] builds:
//!
//! ```rust
//! use kavi::view::{View, data, view};
//!
//! async fn about() -> View {
//!     view("about", data! { team => ["Taylor", "Abigail"] })
//! }
//! ```
//!
//! A view renders when the controller returns it, before middleware sees the
//! response, so middleware shares data such as the signed-in user with
//! [`share`] before it calls the next layer.
//!
//! Views need the `views` feature. Templates are read from disk when they
//! render first, and again after an edit while `APP_DEBUG` is on. Configure
//! namespaces, data shared with every view, and filters of your own with
//! [`Configuration::with_views`](crate::foundation::Configuration::with_views).
//!
//! # Template helpers
//!
//! Every template has the globals `app_name` and `app_url`, and these
//! functions and filters:
//!
//! - `url(path)`: an absolute URL for a path on the current request's origin.
//! - `action(name, ..)`: an absolute URL to the route whose controller's path ends with
//!   `name`, such as `posts::show`, as [`crate::routing::url::action`] makes. Positional
//!   values fill the route's parameters, a map such as a model fills one with
//!   its `id` or the field the placeholder names, and named values fill
//!   parameters by name or become the query string.
//! - `csrf_token()` and `csrf_field()`, the session's CSRF token, and a hidden
//!   `_token` input for a form.
//! - `session(key)`, `old(field, default)`, and `error(field, form=..)`, with
//!   the `errors` and `form_errors` maps of a failed submission's messages.
//! - `head()`, the page's head metadata as tags, as
//!   [`head::render`] renders them.
//! - `csp_nonce()`, the nonce from [`use_csp_nonce`].
//! - `attributes(attrs)`, the HTML attributes a macro component accepts, with
//!   `merge(..)`, `only(..)`, `except(..)`, `has(name)`, and `get(name)`.
//! - The filters `js`, as [`js`] encodes, `date(format, tz=..)`, `for_humans`,
//!   and `compact_for_humans`.
//!
//! The session helpers need the `session` feature and a route that starts a
//! session.

mod attributes;
mod config;
mod data;
mod dates;
mod environment;
mod error;
mod finder;
pub mod head;
mod helpers;

use std::{cell::RefCell, collections::BTreeMap, panic::Location, rc::Rc, sync::Arc};

pub use kavi_macros::View;
pub use minijinja;
use minijinja::Value;
use serde::Serialize;

pub use config::ViewConfig;
pub(crate) use config::Views;
pub use data::{IntoViewData, ViewData};
pub(crate) use environment::Environments;
use environment::Format;
pub use error::TemplateError;
pub use finder::{ViewError, ViewSource};

pub use crate::http::Html;
use head::Head;

#[doc(inline)]
pub use crate::__view_data as data;
use crate::{
    Error,
    context::{self, Context},
    http::{IntoResponse, Response, StatusCode, response::html_response, sse::Event},
};

/// A view: a template's name and the data it displays.
///
/// Return it from a controller, or render it with [`View::render`]. As a
/// response it is `200 OK` with `text/html`; a view that fails to render
/// becomes a `500` that reaches the application's error handler.
#[must_use = "a view does nothing unless it's returned or rendered"]
#[derive(Clone, Debug)]
pub struct View {
    name: String,
    data: ViewData,
    block: Option<String>,
    status: Option<StatusCode>,
    location: &'static Location<'static>,
    /// The type a derived view was made from, named in errors in place of
    /// where it was made.
    typed: Option<&'static str>,
    /// The page's own head metadata.
    head: Option<Arc<Head>>,
}

/// Creates a view of the template `name` with `data`.
///
/// `name` uses dots for directories, without the extension: `users.index` is
/// `resources/views/users/index.html`. A package's views are named with their
/// namespace, as in `billing::invoice`. The data is any `Serialize` value
/// that serializes to a map, such as a struct or what [`data!`] builds, or
/// `()` for none.
///
/// The template isn't looked up until the view renders, so a missing view
/// fails then.
#[track_caller]
pub fn view(name: impl Into<String>, data: impl IntoViewData) -> View {
    View {
        name: name.into(),
        data: data.into_view_data(),
        block: None,
        status: None,
        location: Location::caller(),
        typed: None,
        head: None,
    }
}

/// Converts a value into a [`View`](struct@View).
///
/// `#[derive(View)]` implements it for a struct, along with `IntoResponse`, so
/// a controller can return the struct itself, or render part of it with the
/// methods here.
pub trait IntoView {
    /// Converts the value into a view.
    fn into_view(self) -> View;

    /// Renders only the `{% block %}` named `block`, as
    /// [`View::fragment`] does.
    #[inline]
    fn fragment(self, block: impl Into<String>) -> View
    where
        Self: Sized,
    {
        self.into_view().fragment(block)
    }

    /// Renders only `block` when `condition` is true, as
    /// [`View::fragment_if`] does.
    #[inline]
    fn fragment_if(self, condition: bool, block: impl Into<String>) -> View
    where
        Self: Sized,
    {
        self.into_view().fragment_if(condition, block)
    }

    /// Sets the page's head metadata, as [`View::with_head`] does.
    #[inline]
    fn with_head(self, head: impl Into<Head>) -> View
    where
        Self: Sized,
    {
        self.into_view().with_head(head)
    }
}

impl IntoView for View {
    #[inline]
    fn into_view(self) -> View {
        self
    }
}

impl View {
    /// Renders only the `{% block %}` named `block` rather than the whole
    /// page, such as to replace part of a page from a JavaScript request.
    ///
    /// The block renders with the view's data and with anything the template
    /// sets before it, including blocks a child template overrides in its
    /// layout.
    pub fn fragment(mut self, block: impl Into<String>) -> Self {
        self.block = Some(block.into());
        self
    }

    /// Renders only `block` when `condition` is true, as in
    /// `page.fragment_if(partial, "results")`.
    #[inline]
    pub fn fragment_if(self, condition: bool, block: impl Into<String>) -> Self {
        if condition { self.fragment(block) } else { self }
    }

    /// Sets the page's head metadata: its title, description, social cards,
    /// and structured data, which `{{ head() }}` renders in the layout.
    ///
    /// ```rust
    /// use kavi::view::head::Head;
    /// use kavi::view::{View, view};
    ///
    /// fn about() -> View {
    ///     view("about", ()).with_head(Head::new().title("About").description("Who we are."))
    /// }
    /// ```
    ///
    /// It takes precedence over the defaults, the route's head, and
    /// [`head::merge`], and calls stack, later winning. A
    /// model can describe its page with `impl From<&Product> for Head`.
    pub fn with_head(mut self, head: impl Into<Head>) -> Self {
        let head = head.into();
        self.head = Some(Arc::new(match self.head.take() {
            Some(existing) => Arc::unwrap_or_clone(existing).overlay(head),
            None => head,
        }));
        self
    }

    /// Returns the page's own head metadata, if it has any.
    #[inline]
    #[must_use]
    pub fn head(&self) -> Option<&Head> {
        self.head.as_deref()
    }

    /// Responds with another status, such as `422 Unprocessable Content`.
    #[inline]
    pub fn with_status(mut self, status: StatusCode) -> Self {
        self.status = Some(status);
        self
    }

    /// Returns the template's name.
    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the view's own data, without data shared with every view.
    #[inline]
    #[must_use]
    pub fn data(&self) -> &ViewData {
        &self.data
    }

    /// Returns the block to render instead of the whole page, if any.
    #[inline]
    #[must_use]
    pub fn block(&self) -> Option<&str> {
        self.block.as_deref()
    }

    /// Renders the view to HTML, with the data shared with every view and
    /// with the current request's views.
    ///
    /// # Errors
    /// Returns a `500` outside every unit of work, when the views aren't
    /// configured, when the template can't be found, when the data couldn't
    /// be serialized, or when the template fails, with a [`TemplateError`]
    /// naming its file and line.
    pub fn render(&self) -> Result<Html, Error> {
        self.render_as(Format::Html).map(Html::raw)
    }

    /// Renders the view as plain text, displaying values without escaping
    /// them, such as for an email's text body.
    ///
    /// # Errors
    /// Fails as [`View::render`] does.
    pub fn render_text(&self) -> Result<String, Error> {
        self.render_as(Format::PlainText)
    }

    fn render_as(&self, format: Format) -> Result<String, Error> {
        let started = std::time::Instant::now();
        let context = context::current()?;
        let rendered = crate::view::head::rendering(&context, self.head.clone(), || render(&context, self, format))
            .map_err(|error| error.context(self.at()));
        if rendered.is_ok() {
            tracing::debug!(
                target: "kavi::view",
                view = %self.name,
                duration_ms = started.elapsed().as_secs_f64() * 1000.0,
                "view rendered",
            );
        }
        rendered
    }

    /// Where the view was made, or the type it was derived for, for error
    /// messages.
    fn at(&self) -> String {
        if let Some(typed) = self.typed {
            return format!("rendering the view `{}` for `{typed}`", self.name);
        }
        format!(
            "rendering the view `{}` made at {}:{}",
            self.name,
            self.location.file(),
            self.location.line()
        )
    }

    fn respond(self) -> Result<Response, Error> {
        let html = self.render()?;
        let mut response = html_response(html.into_string());
        if let Some(status) = self.status {
            *response.status_mut() = status;
        }
        response.extensions_mut().insert(RenderedView {
            name: self.name,
            data: Arc::new(self.data),
            fragment: self.block,
            head: self.head,
        });
        Ok(response)
    }
}

/// Renders the view, or the error that kept it from rendering.
impl IntoResponse for View {
    fn into_response(self) -> Response {
        self.respond().unwrap_or_else(Error::into_response)
    }

    #[inline]
    fn into_outcome(self) -> Result<Response, Error> {
        self.respond()
    }
}

/// An unnamed event carrying the rendered view as its data. A view that
/// fails to render makes the event invalid, so the stream reports and skips it.
///
/// The view renders when it is converted. A stream that converts as it is
/// read renders each view as the event is sent, within the request, where
/// helpers such as `csrf_token()` work. Converting in a task spawned apart
/// from the request has no request to render in, so the event is invalid.
impl From<View> for Event {
    fn from(view: View) -> Self {
        match view.render() {
            Ok(html) => Self::default().data(html.as_str()),
            Err(error) => Self::invalid(format!("the event's view failed to render: {error}")),
        }
    }
}

/// The view a response rendered, kept as a response extension for tests.
#[derive(Clone, Debug)]
pub struct RenderedView {
    name: String,
    data: Arc<ViewData>,
    fragment: Option<String>,
    head: Option<Arc<Head>>,
}

impl RenderedView {
    /// Returns the template's name.
    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the view's own data.
    #[inline]
    #[must_use]
    pub fn data(&self) -> &ViewData {
        &self.data
    }

    /// Returns the block rendered instead of the whole page, if any.
    #[inline]
    #[must_use]
    pub fn fragment(&self) -> Option<&str> {
        self.fragment.as_deref()
    }

    /// Returns the view's own head metadata, if it had any.
    #[must_use]
    pub fn head(&self) -> Option<&Head> {
        self.head.as_deref()
    }
}

fn render(context: &Context, view: &View, format: Format) -> Result<String, Error> {
    let environments = context
        .app()
        .services
        .built::<Environments>()
        .map_err(|error| error.context("views aren't configured; enable the `views` feature to render them"))?;
    let views = environments.views();
    let data = view.data.to_map()?;
    let request = request_shared(context)?;
    // A later map wins, so the view's own data comes last.
    let ctx = minijinja::value::merge_maps([
        helpers::request_context(),
        Value::from_pairs(views.shared.iter().map(|(name, value)| (name.as_str(), value.clone()))),
        Value::from_pairs(request.iter().map(|(name, value)| (name.as_str(), value.clone()))),
        data,
    ]);

    let environment = environments.get(format);
    let failure = error::Failure {
        name: &view.name,
        finder: &views.finder,
        data: &view.data,
        shared: [&request, &views.shared],
    };
    let failed = |error: minijinja::Error| Error::internal(failure.locate(error));
    let template = environment.get_template(&view.name).map_err(|error| {
        if error.kind() == minijinja::ErrorKind::TemplateNotFound && error.name().is_none() {
            match views.finder.find(&view.name) {
                Err(not_found) => Error::internal(not_found),
                Ok(_) => failed(error),
            }
        } else {
            failed(error)
        }
    })?;
    match view.block.as_deref() {
        None => template.render(ctx).map_err(failed),
        Some(block) => {
            let mut captured = template.render_captured_to(ctx, std::io::sink()).map_err(failed)?;
            captured
                .with_state_mut(|state| state.render_block(block))
                .map_err(failed)
        }
    }
}

/// Returns whether a view with this name exists, in the application's views
/// or a namespace's. Outside every unit of work, or without views
/// configured, nothing exists.
#[must_use]
pub fn exists(name: &str) -> bool {
    context::current()
        .ok()
        .and_then(|context| context.app().services.built::<Environments>().ok())
        .is_some_and(|environments| environments.views().finder.find(name).is_ok())
}

/// Data shared with every view the current unit of work renders.
#[derive(Default)]
struct RequestShared(RefCell<RequestData>);

#[derive(Clone, Default)]
struct RequestData {
    values: BTreeMap<String, Value>,
    failure: Option<Rc<str>>,
}

/// Shares a value with every view rendered for the current request, such as
/// the signed-in user from a middleware. A view's own data takes precedence
/// when names match, and this takes precedence over data shared with every
/// view.
///
/// A view renders when its controller returns it, so middleware shares
/// before it calls the next layer; data shared after that misses the
/// controller's view.
///
/// ```rust
/// use kavi::{Error, dispatch::middleware};
/// use kavi::dispatch::Next;
/// use kavi::http::{Request, Response};
///
/// #[middleware]
/// async fn share_team(request: &mut Request, next: Next<'_>) -> Result<Response, Error> {
///     kavi::view::share("team", "Platform")?;
///     Ok(next.run(request).await)
/// }
/// ```
///
/// A value that can't be serialized fails the views rendered afterwards.
///
/// # Errors
/// Returns an internal error outside every unit of work.
pub fn share(name: &str, value: impl Serialize) -> Result<(), Error> {
    let context = context::current()?;
    // Serialize before borrowing, because serializing may share data itself...
    let value = data::to_value(&value);
    let shared = context.get_or_insert_with(RequestShared::default);
    let mut shared = shared.0.borrow_mut();
    match value {
        Ok(value) => {
            shared.values.insert(name.to_owned(), value);
        }
        Err(reason) => {
            shared
                .failure
                .get_or_insert_with(|| format!("the shared view data `{name}` can't be serialized: {reason}").into());
        }
    }
    Ok(())
}

fn request_shared(context: &Context) -> Result<BTreeMap<String, Value>, Error> {
    let Some(shared) = context.get::<RequestShared>() else {
        return Ok(BTreeMap::new());
    };
    let shared = shared.0.borrow();
    match &shared.failure {
        Some(failure) => Err(Error::internal(SharedError(failure.to_string()))),
        None => Ok(shared.values.clone()),
    }
}

/// Data shared with the request's views couldn't be serialized.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct SharedError(String);

/// The Content Security Policy nonce of the current request.
#[derive(Default)]
struct CspNonce(RefCell<Option<String>>);

/// Sets the Content Security Policy nonce for the current request, which
/// templates read with `{{ csp_nonce() }}` for inline `<script>` and `<style>`
/// tags. An empty nonce clears it.
///
/// ```rust
/// use kavi::{Error, dispatch::middleware};
/// use kavi::dispatch::Next;
/// use kavi::http::{HeaderValue, Request, Response, header};
///
/// #[middleware]
/// async fn csp_headers(request: &mut Request, next: Next<'_>) -> Result<Response, Error> {
///     let nonce = "generated-per-request";
///     kavi::view::use_csp_nonce(nonce)?;
///     let mut response = next.run(request).await;
///     let policy = format!("script-src 'nonce-{nonce}' 'strict-dynamic'; style-src 'nonce-{nonce}'");
///     if let Ok(policy) = HeaderValue::from_str(&policy) {
///         response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, policy);
///     }
///     Ok(response)
/// }
/// ```
///
/// # Errors
/// Returns an internal error outside every unit of work.
pub fn use_csp_nonce(nonce: impl Into<String>) -> Result<(), Error> {
    let nonce = nonce.into();
    let context = context::current()?;
    *context.get_or_insert_with(CspNonce::default).0.borrow_mut() = (!nonce.is_empty()).then_some(nonce);
    Ok(())
}

/// Returns the Content Security Policy nonce set with [`use_csp_nonce`] for
/// the current request, or `None` when none is set.
#[must_use]
pub fn csp_nonce() -> Option<String> {
    context::current()
        .ok()?
        .get::<CspNonce>()
        .and_then(|nonce| nonce.0.borrow().clone())
}

/// Encodes a value as a JavaScript expression that is safe inside a
/// `<script>` and in an attribute with either quote style, such as Alpine's
/// `x-data`. Templates do the same with the `js` filter.
///
/// ```rust
/// let script = kavi::view::js(["Taylor", "<b>"]).unwrap();
/// let expected = r#"JSON.parse(`[\u0022Taylor\u0022,\u0022\u003Cb\u003E\u0022]`)"#;
/// assert_eq!(script.as_str(), expected);
/// ```
///
/// # Errors
/// Returns a `500` when the value can't be serialized as JSON.
pub fn js(value: impl Serialize) -> Result<Html, Error> {
    let json = serde_json::to_string(&value).map_err(Error::internal)?;
    // A template literal works in quoted attributes and in scripts, where
    // character references aren't decoded...
    let mut script = String::with_capacity(json.len() + 16);
    script.push_str("JSON.parse(`");
    for character in json.chars() {
        match character {
            '\\' => script.push_str("\\\\"),
            '"' => script.push_str("\\u0022"),
            '\'' => script.push_str("\\u0027"),
            '`' => script.push_str("\\u0060"),
            '$' => script.push_str("\\u0024"),
            '<' => script.push_str("\\u003C"),
            '>' => script.push_str("\\u003E"),
            '&' => script.push_str("\\u0026"),
            '\u{2028}' => script.push_str("\\u2028"),
            '\u{2029}' => script.push_str("\\u2029"),
            _ => script.push(character),
        }
    }
    script.push_str("`)");
    Ok(Html::raw(script))
}

/// Items generated code refers to, exported as `kavi::__private::view`.
pub(crate) mod generated {
    pub use serde::Serialize;

    use super::{IntoViewData, View, view};

    /// The view a `#[derive(View)]` struct becomes, naming its type in errors.
    #[track_caller]
    pub fn typed(name: &str, data: impl IntoViewData, typed: &'static str) -> View {
        View {
            typed: Some(typed),
            ..view(name, data)
        }
    }

    /// A name from an identifier, without the `r#` of a raw one.
    #[must_use]
    pub fn name(identifier: &str) -> &str {
        identifier.strip_prefix("r#").unwrap_or(identifier)
    }
}
