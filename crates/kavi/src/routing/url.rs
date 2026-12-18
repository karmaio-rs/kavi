//! Generating links to the application's routes from anywhere in a unit of work.
//!
//! Links are resolved against the current worker's routing table, so model
//! methods, mailers, and helpers can link to a route without being handed the
//! table. Each route's group prefixes are included. Code that holds the
//! application can use [`crate::Application::routes`] directly.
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
//!     // `/posts/{post}`
//!     let post = kavi::routing::url::route(show, ShowPost { post: 42 })?;
//!     // `/posts/{post}/comments/{comment}`
//!     let comment = kavi::routing::url::route(show_comment, (42, 7))?;
//!     Ok((post, comment))
//! }
//! ```
//!
//! Templates, which can't name a controller's type, link by the end of the
//! controller's path with [`action`], such as `posts::show`.

use crate::{
    Error, context,
    dispatch::Controller,
    http::Uri,
    routing::{RouteArgs, RouteInfo, Untyped},
};

/// Generates a link to the route `controller` handles.
///
/// The values fill the domain's parameters first, then the path's. Named
/// values that aren't parameters become the query string. Trailing optional
/// parameters may be left out, and an empty value or `None` leaves its
/// parameter out. The link is a path, or for a route with a domain an absolute
/// URL on that host, with the current request's scheme and port, or `https`
/// outside a request.
///
/// # Errors
/// Returns an error outside every unit of work, when the controller doesn't
/// handle exactly one route, or when the values don't fill its parameters.
pub fn route<C: Controller>(controller: C, args: impl RouteArgs<C::Params>) -> Result<Uri, Error> {
    let context = context::current()?;
    let route = context.app().routes.route_of(controller)?;
    link(route, args, context.request().and_then(context::RequestInfo::origin))
}

/// Generates a link to the route whose controller's path ends with `action`,
/// such as `posts::show`, with untyped values, as [`route`] does.
///
/// # Errors
/// Returns an error outside every unit of work, when no controller's path or
/// several end with `action`, or when the values don't fill its parameters.
pub fn action(action: &str, args: impl RouteArgs<Untyped>) -> Result<Uri, Error> {
    let context = context::current()?;
    let route = context.app().routes.route_of_action(action)?;
    link(route, args, context.request().and_then(context::RequestInfo::origin))
}

fn link<K: crate::routing::ParamsKind>(
    route: &RouteInfo,
    args: impl RouteArgs<K>,
    origin: Option<&Uri>,
) -> Result<Uri, Error> {
    // Only a route on another host needs an absolute URL.
    let origin = route.domain().and(origin);
    Ok(route.link(args.into_values()?, origin)?)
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
