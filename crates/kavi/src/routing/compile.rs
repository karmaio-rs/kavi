//! The part of route compilation shared by every worker.
//!
//! Each worker runs the application's route declarations, because controllers
//! and middleware are bound to that worker's services. What the declarations
//! describe, though, is the same on every worker: flat lists of
//! [`RouteSpec`]s and [`FallbackSpec`]s. Parsing their patterns and domains,
//! compiling constraint regexes, checking them, and building the matchers
//! happens once per process, in [`RouteCache`], and every worker whose
//! declarations produce equal specs shares the result.

use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    panic::Location,
    sync::{Arc, Mutex, PoisonError},
};

use regex::Regex;

use super::RouteFile;
use super::{
    Domain, ParamFields, Pattern, PatternError, RouteInfo, RouteProblem,
    matcher::{Candidate, InsertError, Matcher, MatcherBuilder, Patterns},
    params::Captures,
    pattern::{Token, compile_constraint},
    redirect::{Destination, Parameter},
    route::{ConstraintSpec, RouteHead, ScopedBindings, Target},
};
use crate::http::Method;

/// One route as its declarations describe it, before its pattern is compiled.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RouteSpec {
    /// The declaration joined with its group prefixes.
    pub(super) path: String,
    pub(super) domain: Option<String>,
    /// Inherited and own constraints, the closest declaration winning per capture.
    pub(super) constraints: Vec<ConstraintSpec>,
    pub(super) methods: Vec<Method>,
    pub(super) handler: TypeId,
    pub(super) handler_name: &'static str,
    pub(super) target: Target,
    /// The fields the controller's typed parameters require.
    pub(super) params: ParamFields,
    pub(super) middleware: Vec<&'static str>,
    pub(super) scoped_bindings: ScopedBindings,
    pub(super) file: Option<RouteFile>,
    pub(super) head: RouteHead,
    pub(super) location: &'static Location<'static>,
}

/// One fallback as its declarations describe it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FallbackSpec {
    /// The prefix of the paths the fallback handles.
    pub(super) prefix: String,
    pub(super) domain: Option<String>,
    pub(super) constraints: Vec<ConstraintSpec>,
    pub(super) handler_name: &'static str,
    pub(super) middleware: Vec<&'static str>,
    pub(super) scoped_bindings: ScopedBindings,
    pub(super) location: &'static Location<'static>,
}

/// A compiled fallback: the prefix it handles and its host.
#[derive(Debug)]
pub(super) struct FallbackInfo {
    pub(super) pattern: Pattern,
    pub(super) domain: Option<Domain>,
    pub(super) scoped_bindings: ScopedBindings,
    location: &'static Location<'static>,
}

impl Patterns for [RouteInfo] {
    #[inline]
    fn pattern(&self, id: usize) -> &Pattern {
        &self[id].pattern
    }
}

impl Patterns for [FallbackInfo] {
    #[inline]
    fn pattern(&self, id: usize) -> &Pattern {
        &self[id].pattern
    }
}

/// Compiled routes and matchers, shared by every worker that declares them.
pub(super) struct Paths {
    specs: Box<[RouteSpec]>,
    fallback_specs: Box<[FallbackSpec]>,
    pub(super) routes: Box<[RouteInfo]>,
    pub(super) fallbacks: Box<[FallbackInfo]>,
    /// The routes each controller type is registered on, in registration order.
    pub(super) handlers: HashMap<TypeId, Vec<usize>>,
    /// Controller routes by the last segment of their controller's path, for
    /// finding routes by derived name.
    pub(super) names: HashMap<&'static str, Vec<usize>>,
    /// Routes grouped by host: domains in the order first registered, then
    /// routes without a domain.
    pub(super) hosts: Box<[Host]>,
}

/// The routes and fallbacks of one host pattern.
pub(super) struct Host {
    /// The host pattern, or `None` for routes that answer on every host.
    pub(super) domain: Option<Domain>,
    pub(super) methods: MethodMap,
    pub(super) fallbacks: Option<Matcher>,
}

const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<Paths>();
};

impl Host {
    /// Returns whether the host serves a request's host, writing the domain's
    /// captures to `params`. Routes without a domain answer on every host.
    #[inline]
    pub(super) fn accepts(&self, host: Option<&str>, params: &mut Captures) -> bool {
        params.clear();
        match &self.domain {
            None => true,
            Some(domain) => host.is_some_and(|host| domain.matches(host, params)),
        }
    }
}

impl Paths {
    /// Parses, checks, and indexes route and fallback specs.
    ///
    /// Every problem is collected; none stops the others from being found.
    fn compile(specs: Vec<RouteSpec>, fallback_specs: Vec<FallbackSpec>) -> Result<Self, Vec<RouteProblem>> {
        let mut problems = Vec::new();
        let mut regexes = Regexes::default();
        let mut routes = Vec::<RouteInfo>::with_capacity(specs.len());
        let mut handlers = HashMap::<TypeId, Vec<usize>>::new();
        let mut names = HashMap::<&'static str, Vec<usize>>::new();

        for spec in &specs {
            let Some((pattern, domain)) = compile_location(
                &spec.path,
                spec.domain.as_deref(),
                &spec.constraints,
                spec.location,
                &mut regexes,
                &mut problems,
            ) else {
                continue;
            };
            if spec.methods.is_empty() {
                problems.push(RouteProblem::EmptyRoute {
                    path: pattern.as_str().to_owned(),
                    location: spec.location,
                });
            }
            // Each method once, so the matchers don't report a repeat again.
            let mut methods = Vec::with_capacity(spec.methods.len());
            for method in &spec.methods {
                if methods.contains(method) {
                    problems.push(RouteProblem::DuplicateMethod {
                        path: pattern.as_str().to_owned(),
                        method: method.clone(),
                        first: spec.location,
                        second: spec.location,
                    });
                } else {
                    methods.push(method.clone());
                }
            }
            check_params(spec, &pattern, domain.as_ref(), &mut problems);
            if let Target::Redirect { to, .. } = &spec.target {
                check_redirect(spec, to, &pattern, domain.as_ref(), &mut problems);
            }
            if spec.target == Target::Controller {
                handlers.entry(spec.handler).or_default().push(routes.len());
                let last = spec.handler_name.rsplit("::").next().unwrap_or(spec.handler_name);
                names.entry(last).or_default().push(routes.len());
            }
            routes.push(RouteInfo {
                pattern,
                domain,
                methods,
                handler: spec.handler,
                handler_name: spec.handler_name,
                target: spec.target.clone(),
                middleware: spec.middleware.clone().into_boxed_slice(),
                scoped_bindings: spec.scoped_bindings,
                file: spec.file,
                head: spec.head.clone(),
                location: spec.location,
            });
        }

        let mut fallbacks = Vec::with_capacity(fallback_specs.len());
        for spec in &fallback_specs {
            if let Some((pattern, domain)) = compile_location(
                &spec.prefix,
                spec.domain.as_deref(),
                &spec.constraints,
                spec.location,
                &mut regexes,
                &mut problems,
            ) {
                fallbacks.push(FallbackInfo {
                    pattern,
                    domain,
                    scoped_bindings: spec.scoped_bindings,
                    location: spec.location,
                });
            }
        }

        // Conflicts among the routes that compiled are reported with the
        // other problems, so one failed build lists them all.
        let hosts = compile_hosts(&routes, &fallbacks, &mut problems);
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(Self {
            specs: specs.into_boxed_slice(),
            fallback_specs: fallback_specs.into_boxed_slice(),
            routes: routes.into_boxed_slice(),
            fallbacks: fallbacks.into_boxed_slice(),
            handlers,
            names,
            hosts: hosts.into_boxed_slice(),
        })
    }
}

/// Checks that a typed controller's parameter fields name the route's
/// captures, and that a capture the request may leave out has a field that
/// can be absent.
fn check_params(spec: &RouteSpec, pattern: &Pattern, domain: Option<&Domain>, problems: &mut Vec<RouteProblem>) {
    let reason = match &spec.params {
        ParamFields::Untyped => return,
        ParamFields::NotStruct { ty } => format!("`{ty}` must be a struct whose fields name the parameters"),
        ParamFields::Struct { ty, fields, required } => {
            let captures: Vec<&str> = domain
                .into_iter()
                .flat_map(Domain::capture_names)
                .chain(pattern.capture_names())
                .collect();
            let missing: Vec<&str> = captures.iter().copied().filter(|name| !fields.contains(name)).collect();
            let extra: Vec<&str> = fields
                .iter()
                .copied()
                .filter(|field| !captures.contains(field))
                .collect();
            // A capture the request may leave out needs a field that may be absent.
            let absent: Vec<&str> = pattern
                .captures
                .iter()
                .filter(|capture| capture.optional)
                .map(|capture| capture.name.as_str())
                .filter(|name| required.as_deref().is_some_and(|required| required.contains(name)))
                .collect();
            if missing.is_empty() && extra.is_empty() && absent.is_empty() {
                return;
            }
            let mut reasons = Vec::new();
            if !missing.is_empty() {
                reasons.push(format!("has no field for {}", quoted(&missing)));
            }
            if !extra.is_empty() {
                reasons.push(format!("has fields the route doesn't capture: {}", quoted(&extra)));
            }
            if !absent.is_empty() {
                reasons.push(format!(
                    "requires {}, which the route may leave out; make it an `Option` or give it a default",
                    quoted(&absent)
                ));
            }
            format!("`{ty}` {}", reasons.join(", and "))
        }
    };
    problems.push(RouteProblem::Params {
        path: pattern.as_str().to_owned(),
        handler: spec.handler_name,
        location: spec.location,
        reason,
    });
}

/// Checks a redirect's destination against the route's parameters.
fn check_redirect(
    spec: &RouteSpec,
    to: &str,
    pattern: &Pattern,
    domain: Option<&Domain>,
    problems: &mut Vec<RouteProblem>,
) {
    let parameters: Vec<Parameter<'_>> = domain
        .into_iter()
        .flat_map(|domain| &domain.captures)
        .chain(&pattern.captures)
        .map(|capture| Parameter {
            name: &capture.name,
            optional: capture.optional,
        })
        .collect();
    if let Err(reason) = Destination::parse(to).and_then(|destination| destination.check(&parameters)) {
        problems.push(RouteProblem::Redirect {
            path: pattern.as_str().to_owned(),
            to: to.to_owned(),
            location: spec.location,
            reason,
        });
    }
}

fn quoted(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parses a path and domain and applies their constraints, recording problems.
fn compile_location(
    path: &str,
    domain: Option<&str>,
    constraints: &[ConstraintSpec],
    location: &'static Location<'static>,
    regexes: &mut Regexes,
    problems: &mut Vec<RouteProblem>,
) -> Option<(Pattern, Option<Domain>)> {
    let report = |path: &str, source| RouteProblem::Pattern {
        path: path.to_owned(),
        location,
        source,
    };
    let mut pattern = match Pattern::parse(path) {
        Ok(pattern) => pattern,
        Err(source) => {
            problems.push(report(path, source));
            return None;
        }
    };
    // Groups validated their domains; a failure here was already reported.
    let mut domain = match domain.map(Domain::parse).transpose() {
        Ok(domain) => domain,
        Err(_) => return None,
    };
    if let Some(domain) = &domain
        && let Some(name) = domain
            .capture_names()
            .find(|name| pattern.capture_names().any(|path| path == *name))
    {
        problems.push(report(
            pattern.as_str(),
            PatternError::DuplicateCapture { name: name.to_owned() },
        ));
        return None;
    }

    let mut valid = true;
    for constraint in constraints {
        let applied = regexes
            .compile(&constraint.name, &constraint.expression)
            .and_then(|regex| {
                let (name, expression) = (&constraint.name, &constraint.expression);
                match pattern.apply_constraint(name, expression, regex.clone()) {
                    Err(PatternError::UnknownCapture { .. }) if let Some(domain) = &mut domain => {
                        domain.apply_constraint(name, expression, regex)
                    }
                    applied => applied,
                }
            });
        if let Err(source) = applied {
            valid = false;
            // A group's constraint applies to each of its routes; report it once.
            if regexes.reported.insert((constraint.location, constraint.name.clone())) {
                problems.push(RouteProblem::Pattern {
                    path: pattern.as_str().to_owned(),
                    location: constraint.location,
                    source,
                });
            }
        }
    }
    valid.then_some((pattern, domain))
}

/// Constraint regexes compiled once per distinct expression.
#[derive(Default)]
struct Regexes {
    compiled: HashMap<String, Result<Regex, regex::Error>>,
    reported: HashSet<(&'static Location<'static>, String)>,
}

impl Regexes {
    fn compile(&mut self, name: &str, expression: &str) -> Result<Regex, PatternError> {
        let compiled = match self.compiled.get(expression) {
            Some(compiled) => compiled.clone(),
            None => {
                let compiled = compile_constraint(expression);
                self.compiled.insert(expression.to_owned(), compiled.clone());
                compiled
            }
        };
        compiled.map_err(|source| PatternError::InvalidConstraint {
            name: name.to_owned(),
            source,
        })
    }
}

/// Identifies a host pattern with its constraints: routes whose domains differ
/// only in their constraints are matched separately.
#[derive(PartialEq, Eq)]
struct HostKey<'a> {
    text: &'a str,
    constraints: Vec<Option<&'a str>>,
}

impl<'a> HostKey<'a> {
    fn of(domain: &'a Domain) -> Self {
        Self {
            text: domain.as_str(),
            constraints: domain.captures.iter().map(|capture| capture.expression()).collect(),
        }
    }
}

/// Groups routes and fallbacks by host and builds each host's matchers.
fn compile_hosts(routes: &[RouteInfo], fallbacks: &[FallbackInfo], problems: &mut Vec<RouteProblem>) -> Vec<Host> {
    let mut hosts = HostSlots::default();
    let route_hosts: Vec<usize> = routes.iter().map(|route| hosts.slot(route.domain.as_ref())).collect();
    let fallback_hosts: Vec<usize> = fallbacks
        .iter()
        .map(|fallback| hosts.slot(fallback.domain.as_ref()))
        .collect();
    hosts
        .in_order()
        .map(|(host, domain)| {
            let ids: Vec<usize> = (0..routes.len()).filter(|&id| route_hosts[id] == host).collect();
            let fallback_ids: Vec<usize> = (0..fallbacks.len()).filter(|&id| fallback_hosts[id] == host).collect();
            Host {
                domain: domain.cloned(),
                methods: MethodMap::compile(routes, &ids, problems),
                fallbacks: compile_fallbacks(fallbacks, &fallback_ids, problems),
            }
        })
        .collect()
}

/// The distinct hosts of the routes and fallbacks, in the order first seen.
#[derive(Default)]
struct HostSlots<'a> {
    slots: Vec<(Option<HostKey<'a>>, Option<&'a Domain>)>,
}

impl<'a> HostSlots<'a> {
    /// Returns the slot of a domain, adding it when it is new.
    fn slot(&mut self, domain: Option<&'a Domain>) -> usize {
        let key = domain.map(HostKey::of);
        self.slots
            .iter()
            .position(|(known, _)| *known == key)
            .unwrap_or_else(|| {
                self.slots.push((key, domain));
                self.slots.len() - 1
            })
    }

    /// Iterates the slots in matching order: domains in the order first seen,
    /// then the slot for routes without a domain, which answer on every host.
    fn in_order(&self) -> impl Iterator<Item = (usize, Option<&'a Domain>)> + '_ {
        let domains = self.slots.iter().enumerate().filter(|(_, (key, _))| key.is_some());
        let any_host = self.slots.iter().enumerate().filter(|(_, (key, _))| key.is_none());
        domains.chain(any_host).map(|(slot, &(_, domain))| (slot, domain))
    }
}

/// Builds the matcher that finds the fallback with the longest matching prefix.
///
/// Each fallback matches its prefix itself and every path below it, through a
/// trailing catch-all that binds no capture of the fallback's.
fn compile_fallbacks(fallbacks: &[FallbackInfo], ids: &[usize], problems: &mut Vec<RouteProblem>) -> Option<Matcher> {
    if ids.is_empty() {
        return None;
    }
    let mut builder = MatcherBuilder::default();
    for &id in ids {
        let fallback = &fallbacks[id];
        let candidate = Candidate {
            id,
            arity: fallback.pattern.capture_names().len(),
            implicit: false,
        };
        let mut tokens = fallback.pattern.variants().swap_remove(0).tokens;
        let exact = tokens.clone();
        if tokens != [Token::Byte(b'/')] {
            tokens.push(Token::Byte(b'/'));
        }
        tokens.push(Token::CatchAll);
        for tokens in [exact, tokens] {
            if let Err(InsertError::Conflict(prior) | InsertError::Duplicate(prior)) =
                builder.insert(&tokens, candidate, fallbacks)
            {
                problems.push(RouteProblem::Conflict {
                    path: fallback.pattern.as_str().to_owned(),
                    method: Method::GET,
                    first: fallbacks[prior].location,
                    second: fallback.location,
                });
                break;
            }
        }
    }
    Some(builder.finish(fallbacks))
}

/// The methods every HTTP router meets, indexed without hashing.
const STANDARD: [Method; 9] = [
    Method::GET,
    Method::HEAD,
    Method::POST,
    Method::PUT,
    Method::DELETE,
    Method::PATCH,
    Method::OPTIONS,
    Method::CONNECT,
    Method::TRACE,
];

/// One matcher per registered method.
pub(super) struct MethodMap {
    standard: [Option<Matcher>; STANDARD.len()],
    extension: Box<[(Method, Matcher)]>,
}

impl MethodMap {
    /// Builds each method's matcher for some routes, adding implicit HEAD
    /// candidates for GET routes.
    fn compile(routes: &[RouteInfo], ids: &[usize], problems: &mut Vec<RouteProblem>) -> Self {
        let mut builders = Vec::<(Method, MatcherBuilder)>::new();
        for &id in ids {
            let route = &routes[id];
            let variants = route.pattern.variants();
            let implicit_head = route.methods.contains(&Method::GET) && !route.methods.contains(&Method::HEAD);
            let explicit = route.methods.iter().map(|method| (method, false));
            let implicit = implicit_head.then_some((&Method::HEAD, true));
            for (method, implicit) in explicit.chain(implicit) {
                let slot = builders
                    .iter()
                    .position(|(registered, _)| registered == method)
                    .unwrap_or_else(|| {
                        builders.push((method.clone(), MatcherBuilder::default()));
                        builders.len() - 1
                    });
                let paths = &mut builders[slot].1;
                for variant in &variants {
                    let candidate = Candidate {
                        id,
                        arity: variant.arity,
                        implicit,
                    };
                    // An implicit HEAD conflicts exactly when its GET does,
                    // which is already reported.
                    if let Err(error) = paths.insert(&variant.tokens, candidate, routes)
                        && !implicit
                    {
                        let (prior, duplicate) = match error {
                            InsertError::Conflict(prior) => (prior, false),
                            InsertError::Duplicate(prior) => (prior, true),
                        };
                        let (path, method, first, second) = (
                            route.path().to_owned(),
                            method.clone(),
                            routes[prior].location,
                            route.location,
                        );
                        problems.push(if duplicate {
                            RouteProblem::DuplicateMethod {
                                path,
                                method,
                                first,
                                second,
                            }
                        } else {
                            RouteProblem::Conflict {
                                path,
                                method,
                                first,
                                second,
                            }
                        });
                        // One report per route and method.
                        break;
                    }
                }
            }
        }

        let mut standard = [const { None }; STANDARD.len()];
        let mut extension = Vec::new();
        for (method, paths) in builders {
            let matcher = paths.finish(routes);
            match STANDARD.iter().position(|known| *known == method) {
                Some(index) => standard[index] = Some(matcher),
                None => extension.push((method, matcher)),
            }
        }
        Self {
            standard,
            extension: extension.into_boxed_slice(),
        }
    }

    /// Returns the matcher for a method, if any route registers it.
    #[inline]
    pub(super) fn get(&self, method: &Method) -> Option<&Matcher> {
        match STANDARD.iter().position(|known| known == method) {
            Some(index) => self.standard[index].as_ref(),
            None => self
                .extension
                .iter()
                .find_map(|(registered, matcher)| (registered == method).then_some(matcher)),
        }
    }

    /// Iterates every registered method and its matcher.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&Method, &Matcher)> {
        STANDARD
            .iter()
            .zip(&self.standard)
            .filter_map(|(method, matcher)| Some((method, matcher.as_ref()?)))
            .chain(self.extension.iter().map(|(method, matcher)| (method, matcher)))
    }
}

/// Route compilations shared by the workers of one application.
///
/// The first worker compiles its specs and stores the result; a worker whose
/// declarations produce equal specs reuses it. Declarations that differ
/// between workers are compiled separately and never replace the stored
/// result.
#[derive(Default)]
pub(crate) struct RouteCache {
    compiled: Mutex<Option<Arc<Paths>>>,
}

impl RouteCache {
    pub(super) fn compile(
        &self,
        specs: Vec<RouteSpec>,
        fallbacks: Vec<FallbackSpec>,
    ) -> Result<Arc<Paths>, Vec<RouteProblem>> {
        // Holding the lock while compiling makes concurrent workers wait for
        // the first compilation instead of repeating it.
        let mut cached = self.compiled.lock().unwrap_or_else(PoisonError::into_inner);
        match &*cached {
            Some(paths) if *paths.specs == *specs && *paths.fallback_specs == *fallbacks => Ok(Arc::clone(paths)),
            Some(_) => Paths::compile(specs, fallbacks).map(Arc::new),
            None => {
                let paths = Arc::new(Paths::compile(specs, fallbacks)?);
                *cached = Some(Arc::clone(&paths));
                Ok(paths)
            }
        }
    }
}
