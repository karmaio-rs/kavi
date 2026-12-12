use std::{str::Utf8Error, sync::Arc};

use super::{
    CurrentRoute, RouteInfo,
    compile::{Host, Paths},
    current::Matched,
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
    /// No route matched a `GET` or `HEAD` request, and a fallback handles it.
    Fallback {
        controller: &'a dyn ErasedController,
        chain: &'a [usize],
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

    /// Describes a recognized route through the shared catalog.
    #[inline]
    pub(crate) fn current<'a>(&'a self, matched: &'a Matched) -> CurrentRoute<'a> {
        CurrentRoute::new(&self.paths.routes[matched.route], matched)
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
    /// Hosts with a domain are tried first, in registration order, then routes
    /// that answer on every host. The first host whose routes match the path
    /// with any method decides: its route for the method, or a `405` listing
    /// the methods it has. A `GET` or `HEAD` request that no route matches
    /// goes to the fallback with the longest matching prefix on its host.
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
        for candidate in &self.paths.hosts {
            if !candidate.accepts(host, &mut domain_params) {
                continue;
            }
            if let Some(route) = self.route_at(candidate, method, path, &mut params)? {
                let endpoint = &self.endpoints[route];
                if !domain_params.is_empty() {
                    params.insert_many(0, domain_params);
                }
                // Trimming keeps the path's start, so capture ranges index the target's path.
                let target = params.iter().any(Param::borrows_path).then(|| uri.clone());
                return Ok(Recognized::Route {
                    controller: &*endpoint.controller,
                    chain: &endpoint.chain,
                    matched: Matched { route, target, params },
                });
            }
            let allowed = self.allowed(candidate, method, path)?;
            if !allowed.is_empty() {
                return if *method == Method::OPTIONS {
                    Ok(Recognized::Options(allowed))
                } else {
                    Err(RecognitionError::MethodNotAllowed(allowed))
                };
            }
        }

        if matches!(*method, Method::GET | Method::HEAD) {
            for candidate in &self.paths.hosts {
                let Some(fallbacks) = &candidate.fallbacks else {
                    continue;
                };
                if !candidate.accepts(host, &mut domain_params) {
                    continue;
                }
                if let Some(fallback) = fallbacks
                    .at(path, &*self.paths.fallbacks, &mut params)
                    .map_err(RecognitionError::InvalidCapture)?
                {
                    let endpoint = &self.fallbacks[fallback];
                    return Ok(Recognized::Fallback {
                        controller: &*endpoint.controller,
                        chain: &endpoint.chain,
                    });
                }
            }
        }
        Err(RecognitionError::NotFound)
    }

    fn route_at(
        &self,
        host: &Host,
        method: &Method,
        path: &str,
        params: &mut Captures,
    ) -> Result<Option<usize>, RecognitionError> {
        let Some(paths) = host.methods.get(method) else {
            return Ok(None);
        };
        paths
            .at(path, &*self.paths.routes, params)
            .map_err(RecognitionError::InvalidCapture)
    }

    /// The methods a host's routes accept for a path, with `OPTIONS`, which
    /// every recognized path answers; empty when no route matches the path.
    fn allowed(&self, host: &Host, method: &Method, path: &str) -> Result<Vec<Method>, RecognitionError> {
        let mut allowed = Vec::new();
        for (registered, paths) in host.methods.iter() {
            if registered != method
                && paths
                    .matches(path, &*self.paths.routes)
                    .map_err(RecognitionError::InvalidCapture)?
            {
                allowed.push(registered.clone());
            }
        }
        if !allowed.is_empty() {
            if !allowed.contains(&Method::OPTIONS) {
                allowed.push(Method::OPTIONS);
            }
            allowed.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
        }
        Ok(allowed)
    }
}
