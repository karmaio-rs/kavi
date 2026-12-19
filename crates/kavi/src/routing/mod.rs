//! Method-aware routing, groups, resources, and URL generation.
//!
//! A route file is a function that receives a [`Router`] and registers
//! routes on it, by controller: `route.get("/posts/{post}", posts::show)`.
//! Registration returns a [`Route`] for route settings. Groups, started with
//! [`Router::prefix`], [`Router::domain`], [`Router::middleware`], and the
//! other group methods, pass a prefix, a host, middleware, constraints, and
//! binding settings to the routes in their closure. [`Router::resource`] and
//! the [`resource!`] macro register a resource's conventional actions;
//! [`Router::redirect`] registers redirects; [`Router::fallback`] handles
//! unmatched `GET` and `HEAD` requests under a prefix. [`Routing`] collects an
//! application's `web`, `api`, and plain route files.
//!
//! # Patterns
//!
//! Patterns capture segments (`/users/{id}`), parts of segments
//! (`/{file}.json`), and the rest of the path (`/files/{*rest}`). Trailing
//! segments may be optional (`/archive/{year?}/{month?}`), and a capture may
//! name the model field it identifies a model by (`/posts/{post:slug}`).
//! Constraints are full-value regexes set with `constraint` or helpers such as
//! `where_number`. Trailing slashes are not significant, in declarations or in
//! requests. A [`Domain`] such as `{account}.example.com` matches hosts.
//!
//! # Recognition
//!
//! Routes with a matching domain are tried first for the requested method,
//! then routes without one; a `405` lists the methods of every matching host.
//! The Kavi-owned radix matcher uses structural specificity within the
//! requested method. At an equivalent structure, more constrained candidates
//! precede plain captures; ties follow registration order. Constraints inspect
//! once-decoded capture values. A GET route also answers HEAD, and a path
//! whose routes don't handle OPTIONS answers it with the methods they do
//! handle. The selected route is recorded in the request's
//! [`crate::context::Context`]; read it with
//! [`crate::context::Context::route`] as a [`CurrentRoute`], or its parameters
//! with [`crate::http::RequestExt::params`] and [`Bound`] models. A fallback
//! isn't a route, but it reads its group's domain and prefix captures the
//! same way.
//!
//! # Middleware
//!
//! Middleware enters in application-default, outer group, inner group, and
//! route order, then reaches the controller. Code after the continuation
//! returns unwinds in reverse. A scope can opt out of a middleware type it
//! would inherit with `without_middleware`. Controllers and middleware are
//! owned once per worker; the compiler flattens all levels into one ordered
//! chain per endpoint. A request that matches no route, a `405`, and the
//! automatic answer to `OPTIONS` run only the application defaults, not route
//! or group middleware, so middleware that must see them, such as
//! [`crate::http::middleware::cors`], belongs on the application stack.
//!
//! # Building
//!
//! Controllers and middleware declare the services they need. When the
//! application is built, the router binds every one of them to the worker's
//! [`crate::service::Services`]. A failed build reports every problem at
//! once: invalid patterns, conflicts, invalid resources and redirects,
//! parameter types that don't match their routes, and missing services, each
//! with its registration location. Patterns, constraints, and matchers are
//! compiled once per process and shared by every worker. The application's
//! table is [`crate::Application::routes`].
//!
//! # Links
//!
//! A route is linked to by its controller, with [`crate::routing::url::route`],
//! which gives an absolute URL, or [`RoutingTable::path_to`], which gives a
//! path. A controller with `#[controller(params = T)]`
//! takes a `T`, checked at compile time; others take untyped forms through
//! [`RouteArgs`]. Templates link by the end of the controller's path, such as
//! `posts::show`, with [`crate::routing::url::action`].

mod args;
pub(crate) mod binding;
mod compile;
mod current;
mod domain;
mod error;
mod files;
mod group;
mod link;
mod matcher;
mod params;
mod pattern;
mod redirect;
pub(crate) mod resource;
mod route;
mod router;
mod table;
pub mod url;

#[doc(hidden)]
pub use args::{ArgValues, ParamFields};
pub use args::{ParamsKind, RouteArg, RouteArgs, Typed, Untyped};
#[doc(hidden)]
pub use binding::BindingParam;
pub use binding::{BindingError, Bound, RouteModel};
pub(crate) use compile::RouteCache;
pub use current::CurrentRoute;
pub(crate) use current::{Captured, Matched};
pub use domain::Domain;
pub use error::{BuildError, MissingService, RouteProblem, UrlError};
pub use files::{RouteFile, Routing};
pub use group::RouteGroup;
pub use kavi_macros::resource;
pub use params::RouteParams;
pub use pattern::{Pattern, PatternError};
pub use resource::{Action, Actions, Resource, ResourceRoutes};
pub use route::{Route, RouteInfo, RouteTarget, ScopedBindings};
pub use router::Router;
pub use table::RoutingTable;
pub(crate) use table::{RecognitionError, Recognized};
