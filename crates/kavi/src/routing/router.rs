use std::{panic::Location, rc::Rc};

use super::RouteFile;
use super::{
    BuildError, Domain, MissingService, ParamFields, ParamsKind, Pattern, PatternError, Resource, ResourceRoutes,
    Route, RouteGroup, RouteProblem, RoutingTable,
    compile::{FallbackSpec, RouteCache, RouteSpec},
    group::GroupSettings,
    pattern::join,
    redirect::RedirectTo,
    resource::ResourceDeclaration,
    route::{
        ConstraintSpec, MiddlewareOp, RouteDeclaration, RouteHead, ScopedBindings, Target, layer_head, set_constraint,
        take_invalid_head,
    },
    table::Endpoint,
};
use crate::{
    dispatch::{Chains, Controller, IntoMiddleware, Middleware, MiddlewareFactory, defer_controller},
    http::{Method, StatusCode},
    service::Services,
};

/// The methods [`Router::any`] registers.
const ANY: [Method; 7] = [
    Method::GET,
    Method::HEAD,
    Method::POST,
    Method::PUT,
    Method::PATCH,
    Method::DELETE,
    Method::OPTIONS,
];

/// Registers routes. A route file is a function that receives a `Router`:
///
/// ```rust
/// use kavi::{dispatch::controller, routing::Router};
/// use kavi::http::Request;
///
/// #[controller]
/// async fn home(_request: &mut Request) -> &'static str {
///     "Welcome"
/// }
///
/// #[controller]
/// async fn show_user(_request: &mut Request) -> &'static str {
///     "A user"
/// }
///
/// #[controller]
/// async fn dashboard(_request: &mut Request) -> &'static str {
///     "Dashboard"
/// }
///
/// pub fn routes(route: &mut Router) {
///     route.get("/", home);
///     route.get("/users/{user}", show_user).where_number("user");
///
///     route.prefix("/admin").group(|route| {
///         route.get("/", dashboard);
///     });
/// }
/// ```
///
/// A route's controller identifies it, so `url::route(show_user, 1)` links to
/// it. Groups, started with [`Self::prefix`], [`Self::domain`],
/// [`Self::middleware`], and the other group methods, pass their settings to
/// the routes registered in their closure.
///
/// Patterns capture segments (`/users/{id}`), parts of segments
/// (`/{file}.json`), and the rest of the path (`/files/{*rest}`). Trailing
/// segments may be optional (`/archive/{year?}/{month?}`), and a capture may
/// name the model field it identifies a model by (`/posts/{post:slug}`).
/// Literal braces are escaped as `{{` and `}}`, and Unicode literals are
/// encoded. Trailing slashes are not significant, in declarations or requests.
///
/// Recognition looks for a route for the requested method on routes with a
/// matching domain first, then on routes without one. Within them it uses
/// radix static/parameter/catch-all specificity. Constrained captures precede
/// unconstrained candidates of the same shape; equal candidates use
/// registration order. A GET route also answers HEAD. When no route handles
/// the method, a path that routes match with other methods, on any matching
/// host, gets a `405` with an `Allow` header listing them, and an `OPTIONS`
/// request to it gets a `204` with that header. A GET or HEAD request that
/// matches no route reaches the [`fallback`](Self::fallback) for the longest
/// matching prefix, or else gets a `404`. These answers run only the
/// application defaults, not route or group middleware.
///
/// The application builds every worker's router and compiles it against the
/// worker's services, checking that the services each controller and
/// middleware declares are registered. Patterns, constraints, and matchers are
/// compiled once per process and shared by every worker. A failed build lists
/// every problem with its source location. Controllers and middleware need not
/// be `Send` or `Sync`.
#[derive(Default)]
#[must_use]
pub struct Router {
    declarations: Vec<Declaration>,
}

enum Declaration {
    Route(RouteDeclaration),
    Group(GroupSettings, Vec<Declaration>, &'static Location<'static>),
    Resource(ResourceDeclaration),
}

impl Router {
    /// Creates empty route declarations.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a controller for `GET` requests, which also answers `HEAD`.
    #[track_caller]
    pub fn get<C: Controller>(&mut self, path: &str, controller: C) -> Route<'_> {
        self.on([Method::GET], path, controller)
    }

    /// Registers a controller for `POST` requests.
    #[track_caller]
    pub fn post<C: Controller>(&mut self, path: &str, controller: C) -> Route<'_> {
        self.on([Method::POST], path, controller)
    }

    /// Registers a controller for `PUT` requests.
    #[track_caller]
    pub fn put<C: Controller>(&mut self, path: &str, controller: C) -> Route<'_> {
        self.on([Method::PUT], path, controller)
    }

    /// Registers a controller for `PATCH` requests.
    #[track_caller]
    pub fn patch<C: Controller>(&mut self, path: &str, controller: C) -> Route<'_> {
        self.on([Method::PATCH], path, controller)
    }

    /// Registers a controller for `DELETE` requests.
    #[track_caller]
    pub fn delete<C: Controller>(&mut self, path: &str, controller: C) -> Route<'_> {
        self.on([Method::DELETE], path, controller)
    }

    /// Registers a controller for `OPTIONS` requests, replacing the automatic answer.
    #[track_caller]
    pub fn options<C: Controller>(&mut self, path: &str, controller: C) -> Route<'_> {
        self.on([Method::OPTIONS], path, controller)
    }

    /// Registers a controller for `GET`, `HEAD`, `POST`, `PUT`, `PATCH`,
    /// `DELETE`, and `OPTIONS` requests.
    #[track_caller]
    pub fn any<C: Controller>(&mut self, path: &str, controller: C) -> Route<'_> {
        self.on(ANY, path, controller)
    }

    /// Registers a controller for the given methods, which may be extension
    /// methods. Matching is exact and case-sensitive.
    ///
    /// An empty list or a repeated method fails when the routes are built.
    #[track_caller]
    pub fn on<C: Controller>(
        &mut self,
        methods: impl IntoIterator<Item = Method>,
        path: &str,
        controller: C,
    ) -> Route<'_> {
        self.push_route(RouteDeclaration {
            path: path.to_owned(),
            methods: methods.into_iter().collect(),
            controller: defer_controller(controller),
            params: <C::Params as ParamsKind>::fields(),
            target: Target::Controller,
            fallback: false,
            constraints: Vec::new(),
            middleware: Vec::new(),
            scoped_bindings: None,
            head: RouteHead::default(),
            location: Location::caller(),
        })
    }

    /// Redirects one path to another with a `302 Found`, for any method.
    ///
    /// The redirect fills each parameter the destination names with the
    /// request's value for it, wherever it appears, and percent-encodes each
    /// value. A wildcard such as `{*path}` keeps its slashes. In an absolute
    /// destination, only the path, query string, and fragment take parameters.
    ///
    /// ```rust
    /// use kavi::routing::Router;
    ///
    /// fn routes(route: &mut Router) {
    ///     route.redirect("/articles/{post}", "/posts/{post}.html");
    ///     route.redirect("/tags/{tag}", "/search?tag={tag}");
    ///     route.redirect("/old/{page?}", "/posts/{page?}");
    /// }
    /// ```
    ///
    /// Write a parameter that's optional in the route as `{name?}` in the
    /// destination too. When the request leaves it out, a placeholder that is
    /// a whole segment is dropped with its slash, so `/old` redirects to
    /// `/posts`; elsewhere it becomes empty. The application fails to start if
    /// the destination names a parameter the route doesn't have, writes an
    /// optional parameter without `?` or a required one with it, or has path
    /// text after a segment that may be left out.
    #[track_caller]
    pub fn redirect(&mut self, from: &str, to: &str) -> Route<'_> {
        self.redirect_with(from, to, StatusCode::FOUND)
    }

    /// Redirects one path to another with a `301 Moved Permanently`, as
    /// [`Self::redirect`] does.
    #[track_caller]
    pub fn permanent_redirect(&mut self, from: &str, to: &str) -> Route<'_> {
        self.redirect_with(from, to, StatusCode::MOVED_PERMANENTLY)
    }

    #[track_caller]
    fn redirect_with(&mut self, from: &str, to: &str, status: StatusCode) -> Route<'_> {
        self.push_route(RouteDeclaration {
            path: from.to_owned(),
            methods: ANY.to_vec(),
            controller: defer_controller(RedirectTo::new(to, status)),
            params: ParamFields::Untyped,
            target: Target::Redirect {
                to: to.to_owned(),
                status,
            },
            fallback: false,
            constraints: Vec::new(),
            middleware: Vec::new(),
            scoped_bindings: None,
            head: RouteHead::default(),
            location: Location::caller(),
        })
    }

    /// Renders a view for `GET` requests, for a page with no logic behind it,
    /// such as an about page whose content lives in its template.
    ///
    /// ```rust,ignore
    /// route.view("/about", "about");
    /// ```
    ///
    /// The view receives only the data shared with every view; for more,
    /// write a controller. A view route has no controller to link to, so link
    /// to it by its URI. Available with the `views` feature.
    #[cfg(feature = "views")]
    #[track_caller]
    pub fn view(&mut self, path: &str, name: &str) -> Route<'_> {
        self.push_route(RouteDeclaration {
            path: path.to_owned(),
            methods: vec![Method::GET],
            controller: defer_controller(super::redirect::ViewRoute::new(name)),
            params: ParamFields::Untyped,
            target: Target::View { name: name.to_owned() },
            fallback: false,
            constraints: Vec::new(),
            middleware: Vec::new(),
            scoped_bindings: None,
            head: RouteHead::default(),
            location: Location::caller(),
        })
    }

    /// Handles `GET` and `HEAD` requests that match no route, instead of
    /// responding with a `404`.
    ///
    /// In a group with a prefix or domain, the fallback handles the paths
    /// under that prefix on that domain; the longest matching prefix wins. A
    /// later fallback for the same domain and prefix replaces an earlier one,
    /// so an application's fallback takes the place of a package's.
    ///
    /// Any other method that matches no route gets a `404` without running the
    /// fallback or its middleware, so a form posted to a missing page isn't
    /// refused by middleware meant for pages. Like other routes, a fallback
    /// can add middleware or opt out of it. A fallback has no URL of its own.
    ///
    /// A fallback isn't a route, so [`crate::context::Context::route`] is
    /// `None` while it runs. It reads the captures of its group's domain and
    /// prefix, such as `account` in `{account}.example.com`, with
    /// [`crate::http::RequestExt::param`], and binds models with
    /// [`super::Bound`], as a route does.
    #[track_caller]
    pub fn fallback<C: Controller>(&mut self, controller: C) -> Route<'_> {
        self.push_route(RouteDeclaration {
            path: String::new(),
            methods: vec![Method::GET, Method::HEAD],
            controller: defer_controller(controller),
            params: ParamFields::Untyped,
            target: Target::Controller,
            fallback: true,
            constraints: Vec::new(),
            middleware: Vec::new(),
            scoped_bindings: None,
            head: RouteHead::default(),
            location: Location::caller(),
        })
    }

    /// Registers a [`Resource`]'s routes under its name, such as `photos`, or
    /// `photos.comments` for the comments on a photo.
    ///
    /// Each action the resource handles gets its conventional route. The
    /// routes are registered when the returned [`ResourceRoutes`] drops, at the
    /// end of the statement, so its settings can be chained. The
    /// [`super::resource!`] macro calls this method with a module's
    /// controllers.
    #[track_caller]
    pub fn resource(&mut self, name: &str, resource: Resource) -> ResourceRoutes<'_> {
        ResourceRoutes::new(self, name, resource, Location::caller())
    }

    /// Starts a group of routes whose paths share a prefix.
    pub fn prefix(&mut self, prefix: &str) -> RouteGroup<'_> {
        RouteGroup::new(self).prefix(prefix)
    }

    /// Starts a group of routes on a host, as [`RouteGroup::domain`] describes.
    pub fn domain(&mut self, domain: &str) -> RouteGroup<'_> {
        RouteGroup::new(self).domain(domain)
    }

    /// Starts a group of routes that share middleware.
    #[track_caller]
    pub fn middleware(&mut self, middleware: impl IntoMiddleware) -> RouteGroup<'_> {
        RouteGroup::new(self).middleware(middleware)
    }

    /// Starts a group of routes that opt out of middleware of type `M`, as
    /// [`RouteGroup::without_middleware`] describes.
    pub fn without_middleware<M: Middleware>(&mut self) -> RouteGroup<'_> {
        RouteGroup::new(self).without_middleware::<M>()
    }

    /// Starts a group of routes that scope every nested model binding to its
    /// parent, as [`RouteGroup::scope_bindings`] describes.
    pub fn scope_bindings(&mut self) -> RouteGroup<'_> {
        RouteGroup::new(self).scope_bindings()
    }

    /// Starts a group of routes that bind models without scoping them to their
    /// parents, as [`RouteGroup::without_scoped_bindings`] describes.
    pub fn without_scoped_bindings(&mut self) -> RouteGroup<'_> {
        RouteGroup::new(self).without_scoped_bindings()
    }

    /// Starts a group whose routes share head metadata, as
    /// [`RouteGroup::with_head`] describes:
    ///
    /// ```rust,ignore
    /// route.with_head(Head::new().robots(Robots::None)).prefix("/admin").group(|route| {
    ///     route.get("/dashboard", admin::dashboard).with_head(Head::new().title("Dashboard"));
    /// });
    /// ```
    ///
    /// Available with the `views` feature.
    #[cfg(feature = "views")]
    pub fn with_head(&mut self, head: crate::view::head::Head) -> RouteGroup<'_> {
        RouteGroup::new(self).with_head(head)
    }

    /// Groups routes that share only the settings of the enclosing group.
    ///
    /// A route file is a closure, so `route.group(admin::routes)` registers one.
    #[track_caller]
    pub fn group(&mut self, routes: impl FnOnce(&mut Self)) {
        RouteGroup::new(self).group(routes);
    }

    pub(super) fn push_route(&mut self, declaration: RouteDeclaration) -> Route<'_> {
        self.declarations.push(Declaration::Route(declaration));
        let Some(Declaration::Route(declaration)) = self.declarations.last_mut() else {
            unreachable!("the declaration just appended is a route");
        };
        Route { declaration }
    }

    pub(super) fn push_group(&mut self, settings: GroupSettings, router: Self, location: &'static Location<'static>) {
        self.declarations
            .push(Declaration::Group(settings, router.declarations, location));
    }

    pub(super) fn push_resource(&mut self, resource: ResourceDeclaration) {
        self.declarations.push(Declaration::Resource(resource));
    }

    /// Binds every handler to the worker's services and compiles the declarations.
    ///
    /// `defaults` are exclusive application middleware placed at the outer
    /// edge of every route and fallback chain, and around routing rejections,
    /// where a closer instance replaces them. Pattern compilation goes through
    /// `cache`, which shares it with other workers declaring the same routes.
    ///
    /// # Errors
    /// Returns a [`BuildError`] listing every invalid or conflicting
    /// declaration, with its registration location, and every handler whose
    /// services aren't registered. A failed build does not expose a partially
    /// compiled table.
    pub(crate) fn compile(
        self,
        services: &Rc<Services>,
        defaults: Vec<MiddlewareFactory>,
        cache: &RouteCache,
    ) -> Result<RoutingTable, BuildError> {
        let mut compiler = Compiler {
            services,
            chains: Chains::default(),
            routes: Vec::new(),
            fallbacks: Vec::new(),
            missing: Vec::new(),
            problems: Vec::new(),
        };
        let mut table_chain = Vec::new();
        compiler
            .chains
            .extend(&mut table_chain, defaults, services, &mut compiler.missing);
        compiler.compile(
            self.declarations,
            &Inherited {
                prefix: "/",
                domain: None,
                captures: &[],
                constraints: &[],
                chain: &table_chain,
                scoped_bindings: ScopedBindings::default(),
                file: None,
                head: &RouteHead::default(),
            },
        );

        let Compiler {
            chains,
            routes,
            fallbacks,
            missing,
            mut problems,
            ..
        } = compiler;
        let (specs, endpoints): (Vec<_>, Vec<_>) = routes.into_iter().unzip();
        let (fallback_specs, fallback_endpoints): (Vec<_>, Vec<_>) = fallbacks.into_iter().unzip();
        let paths = cache.compile(specs, fallback_specs);
        problems.extend(missing.into_iter().map(RouteProblem::MissingService));
        let paths = match paths {
            Ok(paths) if problems.is_empty() => paths,
            compiled => {
                if let Err(more) = compiled {
                    problems.extend(more);
                }
                return Err(BuildError::from_problems(problems).expect("a failed build has problems"));
            }
        };
        // Every handler bound, or its missing services would be problems.
        let bound = |endpoints: Vec<Option<Endpoint>>| -> Box<[Endpoint]> {
            endpoints
                .into_iter()
                .map(|endpoint| endpoint.expect("a build without problems binds every handler"))
                .collect()
        };
        Ok(RoutingTable {
            paths,
            endpoints: bound(endpoints),
            fallbacks: bound(fallback_endpoints),
            middleware: chains.into_middleware().into_boxed_slice(),
            table_chain: table_chain.into_boxed_slice(),
        })
    }
}

/// What a scope passes down to its declarations.
#[derive(Clone, Copy)]
pub(super) struct Inherited<'a> {
    /// The joined group prefixes.
    pub(super) prefix: &'a str,
    pub(super) domain: Option<&'a str>,
    /// The capture names of the prefix and domain.
    pub(super) captures: &'a [String],
    pub(super) constraints: &'a [ConstraintSpec],
    /// The middleware chain wrapping the scope.
    pub(super) chain: &'a [usize],
    pub(super) scoped_bindings: ScopedBindings,
    /// The route file the scope belongs to.
    pub(super) file: Option<RouteFile>,
    /// The enclosing groups' head metadata.
    pub(super) head: &'a RouteHead,
}

/// Walks one worker's declarations, binding handlers and describing routes.
pub(super) struct Compiler<'s> {
    services: &'s Rc<Services>,
    chains: Chains,
    routes: Vec<(RouteSpec, Option<Endpoint>)>,
    fallbacks: Vec<(FallbackSpec, Option<Endpoint>)>,
    /// Services that bound handlers declare but nothing registers.
    missing: Vec<MissingService>,
    problems: Vec<RouteProblem>,
}

impl Compiler<'_> {
    fn compile(&mut self, declarations: Vec<Declaration>, scope: &Inherited<'_>) {
        for declaration in declarations {
            match declaration {
                Declaration::Route(route) => self.route(route, scope),
                Declaration::Group(settings, declarations, location) => {
                    self.group(settings, declarations, location, scope);
                }
                Declaration::Resource(resource) => resource.compile(self, scope),
            }
        }
    }

    fn route(&mut self, mut route: RouteDeclaration, scope: &Inherited<'_>) {
        let mut chain = scope.chain.to_vec();
        self.apply(&mut chain, std::mem::take(&mut route.middleware));
        self.add_route(route, chain, scope);
    }

    /// Describes a route whose middleware chain is complete, and binds its controller.
    pub(super) fn add_route(&mut self, mut route: RouteDeclaration, chain: Vec<usize>, scope: &Inherited<'_>) {
        let path = join(scope.prefix, &route.path);
        if let Some(problem) = take_invalid_head(&mut route.head, &path, route.location) {
            self.problems.push(problem);
        }
        let mut constraints = scope.constraints.to_vec();
        for constraint in route.constraints {
            set_constraint(&mut constraints, constraint);
        }
        let middleware = self.chains.names(&chain);
        let (handler, handler_name) = (route.controller.type_id(), route.controller.name());
        let endpoint = route
            .controller
            .bind(self.services, &mut self.missing)
            .map(|controller| Endpoint {
                controller,
                chain: chain.into_boxed_slice(),
            });
        let domain = scope.domain.map(str::to_owned);
        if route.fallback {
            let spec = FallbackSpec {
                prefix: join(scope.prefix, &route.path),
                domain,
                constraints,
                handler_name,
                middleware,
                scoped_bindings: route.scoped_bindings.unwrap_or(scope.scoped_bindings),
                location: route.location,
            };
            // A later fallback for the same domain and prefix replaces an earlier one.
            match self
                .fallbacks
                .iter_mut()
                .find(|(prior, _)| prior.domain == spec.domain && prior.prefix == spec.prefix)
            {
                Some(prior) => *prior = (spec, endpoint),
                None => self.fallbacks.push((spec, endpoint)),
            }
            return;
        }
        let spec = RouteSpec {
            path: join(scope.prefix, &route.path),
            domain,
            constraints,
            methods: route.methods,
            handler,
            handler_name,
            target: route.target,
            params: route.params,
            middleware,
            scoped_bindings: route.scoped_bindings.unwrap_or(scope.scoped_bindings),
            file: scope.file,
            head: layer_head(scope.head, route.head),
            location: route.location,
        };
        self.routes.push((spec, endpoint));
    }

    fn group(
        &mut self,
        settings: GroupSettings,
        declarations: Vec<Declaration>,
        location: &'static Location<'static>,
        scope: &Inherited<'_>,
    ) {
        let prefix = join(scope.prefix, &settings.prefix);
        let domain = settings.domain.as_deref().or(scope.domain);
        let Some(captures) = self.group_captures(&prefix, domain, location) else {
            return;
        };
        let mut constraints = scope.constraints.to_vec();
        for constraint in settings.constraints {
            if captures.contains(&constraint.name) {
                set_constraint(&mut constraints, constraint);
            } else {
                self.problems.push(RouteProblem::Pattern {
                    path: prefix.clone(),
                    location: constraint.location,
                    source: PatternError::UnknownCapture { name: constraint.name },
                });
            }
        }
        let mut chain = scope.chain.to_vec();
        self.apply(&mut chain, settings.middleware);
        let mut own = settings.head;
        if let Some(problem) = take_invalid_head(&mut own, &prefix, location) {
            self.problems.push(problem);
        }
        let head = layer_head(scope.head, own);
        self.compile(
            declarations,
            &Inherited {
                prefix: &prefix,
                domain,
                captures: &captures,
                constraints: &constraints,
                chain: &chain,
                scoped_bindings: settings.scoped_bindings.unwrap_or(scope.scoped_bindings),
                file: settings.file.or(scope.file),
                head: &head,
            },
        );
    }

    /// Validates a group's prefix and domain once, so their problems are
    /// reported at the group rather than at each of its routes, and returns
    /// their capture names.
    fn group_captures(
        &mut self,
        prefix: &str,
        domain: Option<&str>,
        location: &'static Location<'static>,
    ) -> Option<Vec<String>> {
        let pattern = Pattern::parse(prefix)
            .map_err(|source| RouteProblem::Pattern {
                path: prefix.to_owned(),
                location,
                source,
            })
            .and_then(|pattern| {
                if pattern.has_catch_all() || pattern.has_optional() {
                    Err(RouteProblem::TerminalPrefix {
                        path: prefix.to_owned(),
                        location,
                    })
                } else {
                    Ok(pattern)
                }
            });
        let domain = domain.map(|text| {
            Domain::parse(text).map_err(|source| RouteProblem::Pattern {
                path: text.to_owned(),
                location,
                source,
            })
        });
        match (pattern, domain.transpose()) {
            (Ok(pattern), Ok(domain)) => Some(
                domain
                    .iter()
                    .flat_map(Domain::capture_names)
                    .chain(pattern.capture_names())
                    .map(str::to_owned)
                    .collect(),
            ),
            (pattern, domain) => {
                // An inherited domain was validated by the group that declared
                // it, whose routes aren't compiled when it is invalid.
                self.problems.extend(pattern.err().into_iter().chain(domain.err()));
                None
            }
        }
    }

    /// Applies a scope's middleware steps to a chain, in declaration order.
    pub(super) fn apply(&mut self, chain: &mut Vec<usize>, middleware: Vec<MiddlewareOp>) {
        for step in middleware {
            match step {
                MiddlewareOp::Add(factories) => {
                    self.chains.extend(chain, factories, self.services, &mut self.missing);
                }
                MiddlewareOp::Without(type_id) => self.chains.exclude(chain, type_id),
            }
        }
    }

    /// Binds middleware shared by several routes, returning their indexes.
    pub(super) fn bind(&mut self, factories: Vec<MiddlewareFactory>) -> Vec<usize> {
        self.chains.bind(factories, self.services, &mut self.missing)
    }

    #[inline]
    pub(super) fn chains(&self) -> &Chains {
        &self.chains
    }

    #[inline]
    pub(super) fn problem(&mut self, problem: RouteProblem) {
        self.problems.push(problem);
    }
}
