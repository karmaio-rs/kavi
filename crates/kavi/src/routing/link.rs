//! Generating links to routes: by controller, or by a name derived from the
//! controller's path, as templates do.

use std::{any::TypeId, fmt::Write};

use super::{
    RouteArgs, RouteInfo, RoutingTable, Untyped, UrlError,
    args::ArgValues,
    pattern::{absolute_url, encode_query},
};
use crate::{
    dispatch::Controller,
    http::{Uri, uri},
};

impl RouteInfo {
    /// Fills the route's domain and path from `values`.
    ///
    /// Leftover named values become the query string. A route without a
    /// domain gives a path, or an absolute URL when `origin` is given. A route
    /// with a domain gives an absolute URL on its host, with the scheme and
    /// port of `origin`, or `https` without one.
    pub(crate) fn link(&self, values: ArgValues<'_>, origin: Option<&Uri>) -> Result<Uri, UrlError> {
        let domain = self.domain.iter().flat_map(|domain| &domain.captures);
        let captures = domain
            .chain(&self.pattern.captures)
            .map(|capture| (capture.name.as_str(), capture.field.as_deref()));
        let resolved = values.resolve(captures)?;
        let host = self
            .domain
            .as_ref()
            .map(|domain| domain.fill(|capture| resolved.get(&capture.name)))
            .transpose()?;
        let mut path = self.pattern.render(|capture| resolved.get(&capture.name))?;
        for (index, (name, value)) in resolved.query.iter().enumerate() {
            path.push(if index == 0 { '?' } else { '&' });
            write!(path, "{}={}", encode_query(name), encode_query(value))?;
        }

        let Some(host) = host else {
            let path = Uri::try_from(path)?;
            return match origin {
                Some(origin) => absolute_url(path, origin),
                None => Ok(path),
            };
        };
        let authority = match origin.and_then(Uri::port_u16) {
            Some(port) => format!("{host}:{port}"),
            None => host,
        };
        let mut parts = uri::Parts::default();
        parts.scheme = Some(origin.and_then(Uri::scheme).cloned().unwrap_or(uri::Scheme::HTTPS));
        parts.authority = Some(authority.parse()?);
        parts.path_and_query = Some(path.parse()?);
        Ok(Uri::from_parts(parts)?)
    }
}

impl RoutingTable {
    /// Returns the route `controller` handles.
    ///
    /// # Errors
    /// Returns an error when the controller handles no route, or several.
    pub fn route_of<C: Controller>(&self, controller: C) -> Result<&RouteInfo, UrlError> {
        let handler = || controller.name().to_owned();
        match self.paths.handlers.get(&TypeId::of::<C>()).map(Vec::as_slice) {
            Some(&[route]) => Ok(&self.paths.routes[route]),
            Some(routes) if !routes.is_empty() => Err(UrlError::AmbiguousHandler {
                handler: handler(),
                routes: routes.len(),
            }),
            _ => Err(UrlError::UnknownHandler { handler: handler() }),
        }
    }

    /// Returns the route whose controller's path ends with `name`, such as
    /// `posts::show` for `app::controllers::posts::show`.
    ///
    /// Names follow the controller, so renaming or moving a controller renames
    /// its route. Write as much of the path as tells the controllers apart.
    ///
    /// # Errors
    /// Returns an error when no controller's path ends with `name`, with a
    /// suggestion when one ends with its last segment; when several do; or
    /// when the controller handles several routes.
    pub fn route_of_action(&self, name: &str) -> Result<&RouteInfo, UrlError> {
        let last = name.rsplit("::").next().unwrap_or(name);
        let candidates = self.paths.names.get(last).map_or(&[][..], Vec::as_slice);
        let matching: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&id| ends_with_path(self.paths.routes[id].handler_name, name))
            .collect();
        let Some(&first) = matching.first() else {
            return Err(UrlError::UnknownRoute {
                name: name.to_owned(),
                suggestion: candidates
                    .first()
                    .map(|&id| self.paths.routes[id].handler_name.to_owned()),
            });
        };
        let handler = self.paths.routes[first].handler;
        if matching.iter().any(|&id| self.paths.routes[id].handler != handler) {
            let mut candidates: Vec<String> = matching
                .iter()
                .map(|&id| format!("`{}`", self.paths.routes[id].handler_name))
                .collect();
            candidates.sort_unstable();
            candidates.dedup();
            return Err(UrlError::AmbiguousName {
                name: name.to_owned(),
                candidates,
            });
        }
        match matching.as_slice() {
            [route] => Ok(&self.paths.routes[*route]),
            routes => Err(UrlError::AmbiguousHandler {
                handler: self.paths.routes[first].handler_name.to_owned(),
                routes: routes.len(),
            }),
        }
    }

    /// Generates a link to the route `controller` handles.
    ///
    /// The values fill the domain's captures first, then the path's. Named
    /// values that no capture takes become the query string. Trailing optional
    /// parameters may be left out, and an empty value or `None` leaves its
    /// parameter out. The result is a path, or an absolute `https` URL for a
    /// route with a domain.
    ///
    /// # Errors
    /// Returns an error when the controller doesn't handle exactly one route,
    /// or when the values don't fill its captures.
    pub fn path_to<C: Controller>(&self, controller: C, args: impl RouteArgs<C::Params>) -> Result<Uri, UrlError> {
        self.route_of(controller)?.link(args.into_values()?, None)
    }

    /// Generates an absolute URL to the route `controller` handles, with the
    /// scheme and authority of `origin`, or its domain's host on `origin`'s
    /// scheme and port.
    ///
    /// # Errors
    /// Returns the errors of [`Self::path_to`], or an invalid origin.
    pub fn url_to<C: Controller>(
        &self,
        controller: C,
        args: impl RouteArgs<C::Params>,
        origin: &Uri,
    ) -> Result<Uri, UrlError> {
        self.route_of(controller)?.link(args.into_values()?, Some(origin))
    }

    /// Generates a link to the route named by its controller's path, as
    /// [`Self::route_of_action`] finds it, with untyped values.
    ///
    /// # Errors
    /// Returns the errors of [`Self::route_of_action`] and [`Self::path_to`].
    pub fn path_to_action(&self, name: &str, args: impl RouteArgs<Untyped>) -> Result<Uri, UrlError> {
        self.route_of_action(name)?.link(args.into_values()?, None)
    }

    /// Generates an absolute URL to the route named by its controller's path.
    ///
    /// # Errors
    /// Returns the errors of [`Self::route_of_action`] and [`Self::url_to`].
    pub fn url_to_action(&self, name: &str, args: impl RouteArgs<Untyped>, origin: &Uri) -> Result<Uri, UrlError> {
        self.route_of_action(name)?.link(args.into_values()?, Some(origin))
    }
}

/// Whether a controller's path is `name` or ends with `::name`.
fn ends_with_path(path: &str, name: &str) -> bool {
    path.strip_suffix(name)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with("::"))
}
