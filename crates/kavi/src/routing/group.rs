use std::{any::TypeId, panic::Location};

use super::{
    RouteFile, Router,
    pattern::join,
    route::{ConstraintSpec, MiddlewareOp, RouteHead, ScopedBindings, constraint_helpers, set_constraint},
};
use crate::dispatch::{IntoMiddleware, Middleware};

/// A group of routes being configured, from [`Router::prefix`] and the other
/// group methods. Finish it with [`RouteGroup::group`].
///
/// Settings apply to every route registered in the group's closure, and to
/// nested groups, which can add to them:
///
/// ```rust
/// use kavi::{dispatch::controller, routing::Router};
/// use kavi::http::Request;
///
/// #[controller]
/// async fn dashboard(_request: &mut Request) -> &'static str {
///     "Dashboard"
/// }
///
/// fn routes(route: &mut Router) {
///     route.prefix("/admin").domain("{account}.example.com").group(|route| {
///         route.get("/", dashboard);
///     });
/// }
/// ```
#[must_use = "a route group does nothing until `.group(..)` is called"]
pub struct RouteGroup<'a> {
    router: &'a mut Router,
    settings: GroupSettings,
}

/// What a group adds to the scope it is declared in.
#[derive(Default)]
pub(super) struct GroupSettings {
    /// The prefix relative to the enclosing scope.
    pub(super) prefix: String,
    /// A host pattern replacing the inherited one.
    pub(super) domain: Option<String>,
    pub(super) middleware: Vec<MiddlewareOp>,
    pub(super) constraints: Vec<ConstraintSpec>,
    pub(super) scoped_bindings: Option<ScopedBindings>,
    /// The route file the group's routes belong to.
    pub(super) file: Option<RouteFile>,
    /// Head metadata over the enclosing scope's.
    pub(super) head: RouteHead,
}

impl<'a> RouteGroup<'a> {
    pub(super) fn new(router: &'a mut Router) -> Self {
        Self {
            router,
            settings: GroupSettings::default(),
        }
    }

    /// Sets head metadata for the group's routes, over the enclosing group's.
    /// A route's own head, and an inner group's, take precedence. Available
    /// with the `views` feature.
    #[cfg(feature = "views")]
    pub fn with_head(mut self, head: crate::view::head::Head) -> Self {
        self.settings.head = super::route::layer_head(&self.settings.head.take(), Some(head));
        self
    }

    /// Prefixes the URIs of the group's routes.
    ///
    /// Boundary and trailing slashes are not significant. A prefix may contain
    /// ordinary captures, but not catch-all or optional ones, which must end a
    /// path.
    pub fn prefix(mut self, prefix: &str) -> Self {
        self.settings.prefix = join(&self.settings.prefix, prefix);
        self
    }

    /// Sets the host pattern of the group's routes, replacing any inherited one.
    ///
    /// A pattern is a host without a scheme or port, whose labels are literal
    /// or whole captures, as in `{account}.example.com`. Matching ignores
    /// letter case and the port, and uses the host trusted proxies report.
    /// Capture names must be distinct across the domain and the path.
    ///
    /// Routes with a domain take precedence over routes without one, which
    /// answer on every host. Among domains, the one registered first wins. A
    /// route without a domain still answers a method that the domain's routes
    /// for the same path don't handle.
    pub fn domain(mut self, domain: &str) -> Self {
        self.settings.domain = Some(domain.to_owned());
        self
    }

    /// Adds middleware to the group's routes, inside the enclosing groups' middleware.
    #[track_caller]
    pub fn middleware(mut self, middleware: impl IntoMiddleware) -> Self {
        self.settings
            .middleware
            .push(MiddlewareOp::Add(middleware.into_group().into_entries()));
        self
    }

    /// Opts the group's routes out of middleware of type `M`, as
    /// [`super::Route::without_middleware`] does.
    ///
    /// It removes `M` wherever the group's routes would inherit it, including
    /// a route file's middleware group and application defaults. Nested
    /// groups inherit the exclusion, though middleware they add afterwards runs.
    pub fn without_middleware<M: Middleware>(mut self) -> Self {
        self.settings.middleware.push(MiddlewareOp::Without(TypeId::of::<M>()));
        self
    }

    /// Sets or replaces a constraint on a capture of the group's prefix or domain.
    ///
    /// It applies to the group's routes, which may replace it. Unknown captures
    /// and invalid expressions fail when the routes are built.
    #[track_caller]
    pub fn constraint(mut self, name: impl Into<String>, regex: impl Into<String>) -> Self {
        set_constraint(
            &mut self.settings.constraints,
            ConstraintSpec {
                name: name.into(),
                expression: regex.into(),
                location: Location::caller(),
            },
        );
        self
    }

    constraint_helpers!(Self);

    /// Marks the group's routes as belonging to a route file.
    pub(crate) fn file(mut self, file: RouteFile) -> Self {
        self.settings.file = Some(file);
        self
    }

    /// Scopes every nested model binding of the group's routes to its parent,
    /// as [`super::Route::scope_bindings`] does.
    pub fn scope_bindings(mut self) -> Self {
        self.settings.scoped_bindings = Some(ScopedBindings::All);
        self
    }

    /// Binds each model of the group's routes by its own parameter alone, as
    /// [`super::Route::without_scoped_bindings`] does.
    pub fn without_scoped_bindings(mut self) -> Self {
        self.settings.scoped_bindings = Some(ScopedBindings::None);
        self
    }

    /// Registers the group's routes.
    ///
    /// The closure runs immediately, with a router for the group. A route file
    /// is such a closure, so `route.prefix("/admin").group(admin::routes)`
    /// mounts one.
    #[track_caller]
    pub fn group(self, routes: impl FnOnce(&mut Router)) {
        let mut router = Router::new();
        routes(&mut router);
        self.router.push_group(self.settings, router, Location::caller());
    }
}
