use std::{str::Utf8Error, sync::Arc};

use super::{
    CurrentRoute, RouteInfo,
    compile::Paths,
    current::{Captured, Matched, Selected},
    params::{Captures, Param},
    pattern::trim_request_path,
};
use crate::{
    dispatch::{ErasedController, ErasedMiddleware},
    http::{Method, Uri},
};

/// A route's bound controller and the indexes of its middleware chain.
pub(super) struct Endpoint {
    pub(super) controller: Box<dyn ErasedController>,
    pub(super) chain: Box<[usize]>,
}

/// What recognition selected for a request.
pub(crate) enum Recognized<'a> {
    /// A route matched; its captures go to the request's context.
    Route {
        controller: &'a dyn ErasedController,
        chain: &'a [usize],
        matched: Matched,
    },
    /// No route matched a `GET` or `HEAD` request, and a fallback handles it;
    /// its group's captures go to the request's context.
    Fallback {
        controller: &'a dyn ErasedController,
        chain: &'a [usize],
        matched: Matched,
    },
    /// An `OPTIONS` request for a path whose routes don't handle `OPTIONS`;
    /// the response lists the methods they do handle.
    Options(Vec<Method>),
}

/// Route-recognition failures; Application chooses their HTTP responses.
pub(crate) enum RecognitionError {
    InvalidCapture(Utf8Error),
    MethodNotAllowed(Vec<Method>),
    NotFound,
}

/// Immutable route catalog, matchers, and bound dispatch endpoints.
///
/// The patterns and matchers are compiled once per process and shared by
/// every worker; the controllers and middleware chains are bound to this
/// worker's services.
///
/// The application asks the table to recognize the effective method, host,
/// and URI after application middleware. It then runs the selected middleware
/// and controller. The table never invokes handlers, renders errors, or
/// finalizes responses. Changing the request in route middleware does not
/// select another route. Path matching is case-sensitive, ignores the query
/// and trailing slashes, and preserves repeated inner slashes; host matching
/// ignores case. Captures are percent-decoded once.
#[must_use]
pub struct RoutingTable {
    pub(super) paths: Arc<Paths>,
    pub(super) endpoints: Box<[Endpoint]>,
    pub(super) fallbacks: Box<[Endpoint]>,
    pub(super) middleware: Box<[Box<dyn ErasedMiddleware>]>,
    pub(super) table_chain: Box<[usize]>,
}

impl RoutingTable {
    /// Returns the compiled route catalog in registration order.
    #[inline]
    pub fn routes(&self) -> &[RouteInfo] {
        &self.paths.routes
    }

    /// Describes a recognized route through the shared catalog, or returns
    /// `None` for a fallback, which isn't a route.
    #[inline]
    pub(crate) fn current<'a>(&'a self, matched: &'a Matched) -> Option<CurrentRoute<'a>> {
        match matched.selected {
            Selected::Route(route) => Some(CurrentRoute::new(&self.paths.routes[route], matched)),
            Selected::Fallback(_) => None,
        }
    }

    /// Names the captures of a recognized route or fallback.
    pub(crate) fn captured<'a>(&'a self, matched: &'a Matched) -> Captured<'a> {
        match matched.selected {
            Selected::Route(route) => {
                let route = &self.paths.routes[route];
                Captured::new(route.domain.as_ref(), &route.pattern, route.scoped_bindings, matched)
            }
            Selected::Fallback(fallback) => {
                let fallback = &self.paths.fallbacks[fallback];
                Captured::new(
                    fallback.domain.as_ref(),
                    &fallback.pattern,
                    fallback.scoped_bindings,
                    matched,
                )
            }
        }
    }

    #[inline]
    pub(crate) fn middleware(&self) -> &[Box<dyn ErasedMiddleware>] {
        &self.middleware
    }

    /// The chain that wraps misses, rejections, and automatic responses.
    #[inline]
    pub(crate) fn error_chain(&self) -> &[usize] {
        &self.table_chain
    }

    /// Selects the route for a request's method, host, and target.
    ///
    /// Every host that serves the request's host is tried for the method:
    /// domains in registration order, then routes that answer on every host.
    /// When none has a route for it, a path that some host's routes match with
    /// other methods gets a `405` listing all of them, or the automatic answer
    /// to `OPTIONS`. A `GET` or `HEAD` request that no route matches goes to
    /// the fallback with the longest matching prefix on its host, domains
    /// first. A path whose captures aren't valid UTF-8 once decoded, and that
    /// nothing else matches, is a bad request.
    pub(crate) fn recognize(
        &self,
        method: &Method,
        host: Option<&str>,
        uri: &Uri,
    ) -> Result<Recognized<'_>, RecognitionError> {
        let original = uri.path();
        if !original.starts_with('/') {
            return Err(RecognitionError::NotFound);
        }
        let path = trim_request_path(original);
        let mut domain_params = Captures::new();
        let mut params = Captures::new();
        let mut invalid = None;

        for candidate in &self.paths.hosts {
            let Some(paths) = candidate.methods.get(method) else {
                continue;
            };
            if !candidate.accepts(host, &mut domain_params) {
                continue;
            }
            match paths.at(path, &*self.paths.routes, &mut params) {
                Ok(Some(route)) => {
                    let endpoint = &self.endpoints[route];
                    return Ok(Recognized::Route {
                        controller: &*endpoint.controller,
                        chain: &endpoint.chain,
                        matched: matched(Selected::Route(route), uri, domain_params, params),
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    invalid.get_or_insert(error);
                }
            }
        }

        let mut allowed = Vec::new();
        for candidate in &self.paths.hosts {
            if !candidate.accepts(host, &mut domain_params) {
                continue;
            }
            for (registered, paths) in candidate.methods.iter() {
                if registered == method || allowed.contains(registered) {
                    continue;
                }
                match paths.matches(path, &*self.paths.routes) {
                    Ok(true) => allowed.push(registered.clone()),
                    Ok(false) => {}
                    Err(error) => {
                        invalid.get_or_insert(error);
                    }
                }
            }
        }
        if !allowed.is_empty() {
            // Every recognized path answers `OPTIONS`.
            if !allowed.contains(&Method::OPTIONS) {
                allowed.push(Method::OPTIONS);
            }
            allowed.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
            return if *method == Method::OPTIONS {
                Ok(Recognized::Options(allowed))
            } else {
                Err(RecognitionError::MethodNotAllowed(allowed))
            };
        }

        if matches!(*method, Method::GET | Method::HEAD) {
            for candidate in &self.paths.hosts {
                let Some(fallbacks) = &candidate.fallbacks else {
                    continue;
                };
                if !candidate.accepts(host, &mut domain_params) {
                    continue;
                }
                match fallbacks.at(path, &*self.paths.fallbacks, &mut params) {
                    Ok(Some(fallback)) => {
                        // The trailing catch-all that reaches the paths below
                        // the prefix is no capture of the fallback's.
                        params.truncate(self.paths.fallbacks[fallback].pattern.captures.len());
                        let endpoint = &self.fallbacks[fallback];
                        return Ok(Recognized::Fallback {
                            controller: &*endpoint.controller,
                            chain: &endpoint.chain,
                            matched: matched(Selected::Fallback(fallback), uri, domain_params, params),
                        });
                    }
                    Ok(None) => {}
                    Err(error) => {
                        invalid.get_or_insert(error);
                    }
                }
            }
        }
        Err(invalid.map_or(RecognitionError::NotFound, RecognitionError::InvalidCapture))
    }
}

/// Records a selection's captures: the domain's, then the path's.
fn matched(selected: Selected, uri: &Uri, domain: Captures, mut params: Captures) -> Matched {
    if !domain.is_empty() {
        params.insert_many(0, domain);
    }
    // Trimming keeps the path's start, so capture ranges index the target's path.
    let target = params.iter().any(Param::borrows_path).then(|| uri.clone());
    Matched {
        selected,
        target,
        params,
    }
}
