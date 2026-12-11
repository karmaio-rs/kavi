//! Generating paths to the application's routes from anywhere in a unit of work.
//!
//! Links are resolved against the current worker's routing table, so model
//! methods, mailers, and helpers can link to a route without being handed the
//! table. Each route's group prefixes are included. Code that holds the
//! application can use [`crate::Application::routes`] directly.
//!
//! ```rust
//! use kavi::{Error, controller};
//! use kavi::http::{Request, Uri};
//!
//! #[controller]
//! async fn show(request: &mut Request) -> &'static str {
//!     "A post"
//! }
//!
//! struct Post { id: u64 }
//!
//! impl Post {
//!     fn url(&self) -> Result<Uri, Error> {
//!         kavi::url::route(show(), &[("id", &self.id.to_string())])
//!     }
//! }
//! ```

use crate::{Error, context, dispatch::Controller, http::Uri};

/// Generates the path of the route `controller` is registered on.
///
/// The controller identifies its route by type, so pass the same factory
/// call that registered it, such as `show()`. `params` binds each capture.
///
/// # Errors
/// Returns an error outside every unit of work, when the controller isn't
/// registered on exactly one route, or for invalid capture bindings.
pub fn route<C: Controller>(controller: C, params: &[(&str, &str)]) -> Result<Uri, Error> {
    Ok(context::current()?.app().routes.path_to(&controller, params)?)
}

/// Generates the path of the route with the fully qualified `name`.
///
/// # Errors
/// Returns an error outside every unit of work, for an unknown name, or for
/// invalid capture bindings.
pub fn named(name: &str, params: &[(&str, &str)]) -> Result<Uri, Error> {
    Ok(context::current()?.app().routes.path_for(name, params)?)
}
