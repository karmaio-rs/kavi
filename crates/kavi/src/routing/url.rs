//! Generating links to the application's routes from anywhere in a unit of work.
//!
//! Links are resolved against the current worker's routing table, so model
//! methods, mailers, and helpers can link to a route without being handed the
//! table. Each route's group prefixes are included. Links are absolute URLs,
//! on the current request's origin, or on `APP_URL` outside a request, so a
//! mailer's or job's links work as well as a page's. Code that holds the
//! application can use [`crate::Application::routes`] directly, whose
//! [`crate::routing::RoutingTable::path_to`] gives a path alone.
//!
//! A route is linked to by its controller. A controller with typed parameters
//! takes its parameter struct, checked at compile time; others take a value, a
//! tuple of values in parameter order, or `(name, value)` pairs:
//!
//! ```rust
//! use kavi::{Error, dispatch::controller};
//! use kavi::http::{Request, Uri};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! pub struct ShowPost {
//!     post: u64,
//! }
//!
//! #[controller(params = ShowPost)]
//! async fn show(_request: &mut Request) -> &'static str {
//!     "A post"
//! }
//!
//! #[controller]
//! async fn show_comment(_request: &mut Request) -> &'static str {
//!     "A comment"
//! }
//!
//! fn links() -> Result<(Uri, Uri), Error> {
//!     // `https://example.com/posts/42` for `/posts/{post}`
//!     let post = kavi::routing::url::route(show, ShowPost { post: 42 })?;
//!     // `https://example.com/posts/42/comments/7` for `/posts/{post}/comments/{comment}`
//!     let comment = kavi::routing::url::route(show_comment, (42, 7))?;
//!     Ok((post, comment))
//! }
//! ```
//!
//! Templates, which can't name a controller's type, link by the end of the
//! controller's path with [`action`], such as `posts::show`.

use crate::{
    Error,
    config::AppConfig,
    context::{self, Context},
    dispatch::Controller,
    http::{Uri, uri},
    routing::{RouteArgs, RouteInfo, Untyped},
};

/// Generates an absolute URL to the route `controller` handles.
///
/// The values fill the domain's parameters first, then the path's. Named
/// values that aren't parameters become the query string. Trailing optional
/// parameters may be left out, and an empty value or `None` leaves its
/// parameter out. The URL is on the current request's origin, or on
/// `APP_URL`'s scheme and host outside a request. A route with a domain gets
/// that host, with the same scheme and port.
///
/// # Errors
/// Returns an error outside every unit of work, when the controller doesn't
/// handle exactly one route, or when the values don't fill its parameters.
pub fn route<C: Controller>(controller: C, args: impl RouteArgs<C::Params>) -> Result<Uri, Error> {
    let context = context::current()?;
    let route = context.app().routes.route_of(controller)?;
    link(&context, route, args)
}

/// Generates an absolute URL to the route whose controller's path ends with
/// `action`, such as `posts::show`, with untyped values, as [`route`] does.
///
/// # Errors
/// Returns an error outside every unit of work, when no controller's path or
/// several end with `action`, or when the values don't fill its parameters.
pub fn action(action: &str, args: impl RouteArgs<Untyped>) -> Result<Uri, Error> {
    let context = context::current()?;
    let route = context.app().routes.route_of_action(action)?;
    link(&context, route, args)
}

fn link<K: crate::routing::ParamsKind>(
    context: &Context,
    route: &RouteInfo,
    args: impl RouteArgs<K>,
) -> Result<Uri, Error> {
    let values = args.into_values()?;
    if let Some(origin) = context.request().and_then(context::RequestInfo::origin) {
        return Ok(route.link(values, Some(origin))?);
    }
    // `APP_URL` may name a path; links start at its origin.
    let app = crate::config::<AppConfig>()?;
    let mut parts = uri::Parts::default();
    parts.scheme = app.url.scheme().cloned();
    parts.authority = app.url.authority().cloned();
    parts.path_and_query = Some(uri::PathAndQuery::from_static("/"));
    let origin = Uri::from_parts(parts).map_err(Error::internal)?;
    Ok(route.link(values, Some(&origin))?)
}

/// Joins a path, such as `/about`, onto an origin, such as
/// `https://example.com`. A URL that is already absolute, or starts with
/// `//`, is returned as written.
#[cfg(feature = "views")]
pub(crate) fn join_origin(origin: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") || path.starts_with("//") {
        return path.to_owned();
    }
    let origin = origin.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    format!("{origin}/{path}")
}
