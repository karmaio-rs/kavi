use std::{any::TypeId, collections::HashMap, panic::Location, rc::Rc};

use super::{
    BuildError, Group, Pattern, Resource, ResourceRoutes, Route, RouteInfo, RoutingTable, TypedPath,
    matcher::{Candidate, InsertError, Matcher, MatcherBuilder},
    route::{DeclarationPattern, RouteDeclaration},
    table::Endpoint,
};
use crate::{
    dispatch::{Chains, Controller, ControllerFactory, IntoMiddleware, MiddlewareFactory, defer_controller},
    http::Method,
    services::Services,
};

use super::MissingService;

/// Collects routes, resources, groups, and a root fallback for validation at startup.
///
/// Method registration returns a [`Route`] handle for naming and middleware.
/// Groups inherit path and name prefixes and middleware. Merged routers retain
/// their middleware scopes. When the application is built, the router binds
/// every controller and middleware to the worker's
/// [`crate::services::Services`], checks that the services each one declares
/// are registered, and compiles an immutable [`RoutingTable`].
/// Router middleware covers its entire scope, regardless of when routes are
/// registered. At the root it also wraps fallbacks, misses, and routing errors.
/// Controllers and middleware need not be `Send` or `Sync`. Each worker builds
/// its own router, so routes are registered in `Provider::routes` or the
/// application's `with_routes`.
///
/// Patterns support: `/users/{id}`, `/{file}.json`, and
/// `/files/{*rest}`. Literal braces are escaped as `{{` and `}}`. Recognition
/// uses the requested method first, then radix static/parameter/catch-all
/// specificity within that method. Constrained captures precede unconstrained
/// candidates of the same shape; equal candidates use registration order.
/// Unicode literals are encoded in both declaration styles. [`TypedPath`] supports
/// typed registration without changing the controller's request contract.
#[must_use]
pub struct Router {
    scope: Scope,
}

#[derive(Default)]
struct Scope {
    declarations: Vec<Declaration>,
    middleware: Vec<MiddlewareFactory>,
}

enum Declaration {
    Route(RouteDeclaration),
    Group(Group, Scope, &'static Location<'static>),
    Resource(Resource, Scope, &'static Location<'static>),
    Merge(Scope),
    Fallback(ControllerFactory, &'static Location<'static>),
}

impl Default for Router {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Router {
    /// Creates empty route declarations.
    #[inline]
    pub fn new() -> Self {
        Self {
            scope: Scope::default(),
        }
    }

    /// Compiles declarations whose controllers and middleware need no services.
    ///
    /// An application compiles its routers itself, against its services. Use
    /// this for a standalone routing table, such as one that only generates URLs.
    ///
    /// # Errors
    /// Returns [`BuildError`] for invalid or conflicting declarations, and
    /// [`BuildError::MissingServices`] when any handler declares a service.
    #[inline]
    pub fn build(self) -> Result<RoutingTable, BuildError> {
        self.compile(&Rc::new(Services::empty()), Vec::new())
    }

    /// Adds middleware to this router's whole scope in registration order.
    ///
    /// At the root, middleware wraps every outcome, including the fallback and
    /// routing errors, before group, merged-router, and route middleware. Within a
    /// group closure, it wraps selected routes before nested scopes and route
    /// middleware. A merged router's middleware covers its imported endpoints,
    /// including its fallback, without wrapping siblings or general routing errors.
    /// It applies to routes registered before or after this call. All chains are
    /// compiled when the application is built.
    #[track_caller]
    pub fn middleware(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        self.scope.middleware.extend(middleware.into_group().into_entries());
        self
    }

    /// Registers a controller for an exact, case-sensitive HTTP method.
    ///
    /// Extension methods are supported. Invalid declarations fail at build time.
    #[track_caller]
    pub fn on<C: Controller>(&mut self, method: Method, path: impl Into<String>, controller: C) -> Route<'_> {
        self.methods([method], path, controller)
    }

    /// Registers several methods against one owned controller and middleware chain.
    ///
    /// An empty list, repeated methods, or duplicate registrations fail at build time.
    #[track_caller]
    pub fn methods<C: Controller>(
        &mut self,
        methods: impl IntoIterator<Item = Method>,
        path: impl Into<String>,
        controller: C,
    ) -> Route<'_> {
        self.register(methods, DeclarationPattern::Text(path.into()), controller)
    }

    #[track_caller]
    fn register(
        &mut self,
        methods: impl IntoIterator<Item = Method>,
        pattern: DeclarationPattern,
        controller: impl Controller,
    ) -> Route<'_> {
        self.scope.declarations.push(Declaration::Route(RouteDeclaration {
            pattern,
            constraints: Vec::new(),
            methods: methods.into_iter().collect(),
            controller: defer_controller(controller),
            middleware: Vec::new(),
            name: None,
            location: Location::caller(),
        }));
        let Some(Declaration::Route(declaration)) = self.scope.declarations.last_mut() else {
            unreachable!("the declaration just appended is a route");
        };
        Route { declaration }
    }

    /// Registers an exact HTTP method using a typed path's declared pattern.
    ///
    /// The controller still takes one mutable request reference. Extract the path
    /// value inside the controller through [`crate::http::RequestExt::extract_head`].
    #[track_caller]
    pub fn typed_on<P: TypedPath>(&mut self, method: Method, controller: impl Controller) -> Route<'_> {
        self.typed_methods::<P>([method], controller)
    }

    /// Registers several methods using one typed path and owned controller.
    ///
    /// Group prefixes apply during compilation. URL generation from `P` remains
    /// independent and requires an explicit prefix for mounted paths.
    #[track_caller]
    pub fn typed_methods<P: TypedPath>(
        &mut self,
        methods: impl IntoIterator<Item = Method>,
        controller: impl Controller,
    ) -> Route<'_> {
        self.register(methods, DeclarationPattern::Typed(P::pattern().clone()), controller)
    }

    /// Registers routes in a group with inherited path, name, and middleware configuration.
    ///
    /// The closure runs immediately. Group configuration applies to every route
    /// within it. A child `/` denotes the group base without a trailing slash.
    /// A single slash joins each boundary; other slashes remain significant.
    /// Register middleware on the child router inside the closure.
    #[track_caller]
    pub fn group(&mut self, group: Group, configure: impl FnOnce(&mut Self)) -> &mut Self {
        let mut router = Self::new();
        configure(&mut router);
        self.scope
            .declarations
            .push(Declaration::Group(group, router.scope, Location::caller()));
        self
    }

    /// Registers selected resource actions in their own scope.
    ///
    /// The closure runs immediately. Actions become ordinary named routes with
    /// inherited group prefixes, constraints, and middleware. Only supplied
    /// handlers are registered. Resource middleware covers selected actions,
    /// including implicit HEAD, without wrapping misses or routing errors.
    /// Configuration and route conflicts are validated when the router is built.
    /// Each action's registration location is preserved for diagnostics.
    #[track_caller]
    pub fn resource(&mut self, resource: Resource, configure: impl FnOnce(&mut ResourceRoutes<'_>)) -> &mut Self {
        let mut router = Self::new();
        configure(&mut ResourceRoutes::from_router(&mut router, &resource));
        self.scope
            .declarations
            .push(Declaration::Resource(resource, router.scope, Location::caller()));
        self
    }

    /// Imports another router's declarations while preserving its middleware scope.
    ///
    /// Declaration order is preserved. Parent prefixes, constraints, and middleware
    /// apply to imported routes. Imported middleware wraps only those endpoints,
    /// including an imported root fallback, and runs after parent middleware.
    /// Both routers bind to the same worker's services when built. Merging a fallback into a group or registering multiple root
    /// fallbacks fails at build time. General routing errors use only the outer
    /// router's middleware.
    pub fn merge(&mut self, other: Self) -> &mut Self {
        self.scope.declarations.push(Declaration::Merge(other.scope));
        self
    }

    /// Registers an unnamed root fallback for paths unmatched by every method.
    ///
    /// It runs through table middleware, including for non-path request targets.
    /// It does not handle unsupported methods, malformed captures, or controller errors.
    /// Multiple fallbacks or a fallback within a group fail at build time.
    #[track_caller]
    pub fn fallback<C: Controller>(&mut self, controller: C) -> &mut Self {
        self.scope
            .declarations
            .push(Declaration::Fallback(defer_controller(controller), Location::caller()));
        self
    }

    /// Binds every handler to the worker's services and compiles validated routing declarations.
    ///
    /// Every controller and middleware, including those in groups, merged
    /// scopes, and the fallback, resolves its declared services to keys in
    /// `services`. Missing services are collected across the whole router.
    ///
    /// GET supplies implicit HEAD, with explicit HEAD preferred for the same
    /// shape. Names are globally unique, including on identical paths.
    /// Structurally equivalent patterns may use different capture names and
    /// constraints. Identical selection conditions conflict within one method.
    ///
    /// # Errors
    /// Returns [`BuildError`] for invalid or conflicting declarations, with their
    /// registration locations, and [`BuildError::MissingServices`] listing every
    /// handler whose services aren't registered. A failed build consumes all
    /// declarations and does not expose a partially compiled table.
    pub(crate) fn compile(
        self,
        services: &Rc<Services>,
        defaults: Vec<MiddlewareFactory>,
    ) -> Result<RoutingTable, BuildError> {
        let mut compiler = Compiler {
            services,
            routes: Vec::new(),
            endpoints: Vec::new(),
            names: HashMap::new(),
            handlers: HashMap::new(),
            chains: Chains::default(),
            fallback: None,
            missing: Vec::new(),
        };
        let defaults = compiler.inherit(&[], defaults);
        let table_chain = compiler.inherit(&defaults, self.scope.middleware);
        compiler.compile(
            self.scope.declarations,
            &Pattern::parse("/").expect("static root pattern"),
            "",
            &table_chain,
            true,
        )?;
        if !compiler.missing.is_empty() {
            return Err(BuildError::MissingServices(compiler.missing));
        }

        let paths = compile_methods(&compiler.routes)?;

        Ok(RoutingTable {
            paths,
            names: compiler.names,
            handlers: compiler.handlers,
            routes: compiler.routes,
            endpoints: compiler.endpoints,
            middleware: compiler.chains.into_middleware(),
            table_chain,
            fallback: compiler.fallback.map(|(endpoint, _)| endpoint),
        })
    }
}

macro_rules! methods {
    ($($name:ident, $typed:ident => $method:ident),+ $(,)?) => {$(
        impl Router {
            #[doc = concat!("Registers a controller for `", stringify!($method), "` requests.")]
            #[track_caller]
            pub fn $name<C: Controller>(&mut self, path: impl Into<String>, controller: C) -> Route<'_> {
                self.on(Method::$method, path, controller)
            }

            #[doc = concat!("Registers a controller for `", stringify!($method), "` using a typed path's pattern.")]
            #[track_caller]
            pub fn $typed<P: TypedPath>(&mut self, controller: impl Controller) -> Route<'_> {
                self.typed_on::<P>(Method::$method, controller)
            }
        }
    )+};
}

methods! {
    get, typed_get => GET,
    post, typed_post => POST,
    put, typed_put => PUT,
    patch, typed_patch => PATCH,
    delete, typed_delete => DELETE,
    head, typed_head => HEAD,
    options, typed_options => OPTIONS,
    connect, typed_connect => CONNECT,
    trace, typed_trace => TRACE,
}

struct Compiler<'s> {
    services: &'s Rc<Services>,
    routes: Vec<RouteInfo>,
    endpoints: Vec<Endpoint>,
    names: HashMap<String, usize>,
    /// The routes each controller type is registered on, in registration order.
    handlers: HashMap<TypeId, Vec<usize>>,
    chains: Chains,
    fallback: Option<(Endpoint, &'static Location<'static>)>,
    /// Services that bound handlers declare but nothing registers.
    missing: Vec<MissingService>,
}

impl Compiler<'_> {
    fn compile(
        &mut self,
        declarations: Vec<Declaration>,
        prefix: &Pattern,
        name_prefix: &str,
        inherited: &[usize],
        root: bool,
    ) -> Result<(), BuildError> {
        for declaration in declarations {
            match declaration {
                Declaration::Route(route) => {
                    let mut pattern = match route.pattern {
                        DeclarationPattern::Text(path) => {
                            Pattern::parse(&path).map_err(|source| BuildError::Pattern {
                                path,
                                location: route.location,
                                source,
                            })?
                        }
                        DeclarationPattern::Typed(pattern) => pattern,
                    };
                    pattern.prepend(prefix).map_err(|source| BuildError::Pattern {
                        path: format!("{} + {}", prefix.as_str(), pattern.as_str()),
                        location: route.location,
                        source,
                    })?;
                    for (name, regex) in route.constraints {
                        pattern
                            .set_constraint(&name, &regex)
                            .map_err(|source| BuildError::Pattern {
                                path: pattern.as_str().to_owned(),
                                location: route.location,
                                source,
                            })?;
                    }
                    if route.methods.is_empty() {
                        return Err(BuildError::EmptyRoute {
                            path: pattern.as_str().to_owned(),
                            location: route.location,
                        });
                    }

                    for (i, method) in route.methods.iter().enumerate() {
                        if route.methods[..i].contains(method) {
                            return Err(BuildError::DuplicateMethod {
                                path: pattern.as_str().to_owned(),
                                method: method.clone(),
                                first: route.location,
                                second: route.location,
                            });
                        }
                    }

                    let name = route.name.map(|name| format!("{name_prefix}{name}"));
                    if let Some(name) = &name {
                        if name.is_empty() {
                            return Err(BuildError::EmptyName {
                                path: pattern.as_str().to_owned(),
                                location: route.location,
                            });
                        }
                        if let Some(&id) = self.names.get(name) {
                            return Err(BuildError::DuplicateName {
                                name: name.clone(),
                                first: self.routes[id].location,
                                second: route.location,
                            });
                        }
                        self.names.insert(name.clone(), self.routes.len());
                    }

                    let chain = self.inherit(inherited, route.middleware);

                    self.handlers
                        .entry(route.controller.type_id())
                        .or_default()
                        .push(self.routes.len());
                    self.routes.push(RouteInfo {
                        pattern,
                        methods: route.methods,
                        name,
                        location: route.location,
                    });

                    // An unbound controller is recorded as missing; the build
                    // fails before the table is exposed.
                    if let Some(controller) = route.controller.bind(self.services, &mut self.missing) {
                        self.endpoints.push(Endpoint { controller, chain });
                    }
                }
                Declaration::Group(group, scope, location) => {
                    let mut group_prefix = Pattern::parse(&group.prefix).map_err(|source| BuildError::Pattern {
                        path: group.prefix,
                        location,
                        source,
                    })?;
                    group_prefix.prepend(prefix).map_err(|source| BuildError::Pattern {
                        path: format!("{} + {}", prefix.as_str(), group_prefix.as_str()),
                        location,
                        source,
                    })?;
                    if group_prefix.has_catch_all() {
                        return Err(BuildError::CatchAllPrefix {
                            path: group_prefix.as_str().to_owned(),
                            location,
                        });
                    }
                    for (name, regex) in group.constraints {
                        group_prefix
                            .set_constraint(&name, &regex)
                            .map_err(|source| BuildError::Pattern {
                                path: group_prefix.as_str().to_owned(),
                                location,
                                source,
                            })?;
                    }
                    let name_prefix = format!("{name_prefix}{}", group.name_prefix);
                    let chain = self.inherit(inherited, scope.middleware);
                    self.compile(scope.declarations, &group_prefix, &name_prefix, &chain, false)?;
                }
                Declaration::Resource(resource, scope, location) => {
                    let group = resource.into_group(location)?;
                    self.compile(
                        vec![Declaration::Group(group, scope, location)],
                        prefix,
                        name_prefix,
                        inherited,
                        root,
                    )?;
                }
                Declaration::Merge(scope) => {
                    let chain = self.inherit(inherited, scope.middleware);
                    self.compile(scope.declarations, prefix, name_prefix, &chain, root)?;
                }
                Declaration::Fallback(controller, location) => {
                    if !root {
                        return Err(BuildError::NestedFallback { location });
                    }
                    if let Some((_, first)) = &self.fallback {
                        return Err(BuildError::DuplicateFallback {
                            first,
                            second: location,
                        });
                    }
                    if let Some(controller) = controller.bind(self.services, &mut self.missing) {
                        self.fallback = Some((
                            Endpoint {
                                controller,
                                chain: inherited.to_vec(),
                            },
                            location,
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Extends an outer chain with a scope's middleware.
    fn inherit(&mut self, inherited: &[usize], middleware: Vec<MiddlewareFactory>) -> Vec<usize> {
        let mut chain = Vec::with_capacity(inherited.len() + middleware.len());
        chain.extend_from_slice(inherited);
        self.chains
            .extend(&mut chain, middleware, self.services, &mut self.missing);
        chain
    }
}

fn compile_methods(routes: &[RouteInfo]) -> Result<HashMap<Method, Matcher>, BuildError> {
    let tokens: Vec<_> = routes.iter().map(|route| route.pattern.tokens()).collect();
    let mut methods = HashMap::<Method, Vec<Candidate>>::new();
    for (id, route) in routes.iter().enumerate() {
        for method in &route.methods {
            methods
                .entry(method.clone())
                .or_default()
                .push(Candidate { id, implicit: false });
        }
        if route.methods.contains(&Method::GET) && !route.methods.contains(&Method::HEAD) {
            methods
                .entry(Method::HEAD)
                .or_default()
                .push(Candidate { id, implicit: true });
        }
    }
    let mut methods: Vec<_> = methods.into_iter().collect();
    methods.sort_unstable_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    let mut indexes = HashMap::new();
    for (method, candidates) in methods {
        let mut paths = MatcherBuilder::default();
        for candidate in candidates {
            let route = &routes[candidate.id];
            if let Err(error) = paths.insert(&tokens[candidate.id], candidate, routes) {
                let (id, duplicate) = match error {
                    InsertError::Conflict(id) => (id, false),
                    InsertError::Duplicate(id) => (id, true),
                };
                let path = route.path().to_owned();
                let first = routes[id].location;
                let second = route.location;
                return Err(if duplicate {
                    BuildError::DuplicateMethod {
                        path,
                        method,
                        first,
                        second,
                    }
                } else {
                    BuildError::Conflict {
                        path,
                        method,
                        first,
                        second,
                    }
                });
            }
        }
        indexes.insert(method, paths.finish(routes));
    }
    Ok(indexes)
}
