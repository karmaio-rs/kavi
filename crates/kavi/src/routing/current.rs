use std::{any::type_name, panic::Location};

use serde::de::DeserializeOwned;

use super::{Domain, Pattern, RouteInfo, RouteParams, ScopedBindings, params::Captures, pattern::Capture};
use crate::{
    dispatch::Controller,
    http::{
        Uri,
        extract::{ParamError, ParamsError},
    },
    support::serde::{ErrorKind, Pairs, Scalar},
};

/// What recognition selected for one request: a route or a fallback, and
/// its captures.
///
/// It is stored in the request's [`crate::context::Context`], which needs
/// neither `Send` nor `Clone`, so nothing about the route is copied per
/// request: the route's pattern and names stay in the shared table.
#[derive(Debug)]
pub(crate) struct Matched {
    pub(super) selected: Selected,
    /// The request target as recognized, kept when a capture borrows its path.
    pub(super) target: Option<Uri>,
    /// The domain's captures, then the path's. A fallback's are those of its
    /// group's domain and prefix.
    pub(super) params: Captures,
}

/// The catalog entry recognition selected.
#[derive(Clone, Copy, Debug)]
pub(super) enum Selected {
    /// A route, by its index in the route catalog.
    Route(usize),
    /// A fallback, by its index among the fallbacks.
    Fallback(usize),
}

/// The captures of the request's route or fallback, with their names.
///
/// Parameters and route-model binding read them; a fallback has no
/// [`CurrentRoute`], but it has its group's captures.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Captured<'a> {
    domain: &'a [Capture],
    path: &'a [Capture],
    scoped_bindings: ScopedBindings,
    matched: &'a Matched,
}

impl<'a> Captured<'a> {
    #[inline]
    pub(super) fn new(
        domain: Option<&'a Domain>,
        pattern: &'a Pattern,
        scoped_bindings: ScopedBindings,
        matched: &'a Matched,
    ) -> Self {
        Self {
            domain: domain.map_or(&[], |domain| &domain.captures),
            path: &pattern.captures,
            scoped_bindings,
            matched,
        }
    }

    /// Returns the decoded captures: the domain's, then the path's.
    #[inline]
    pub(crate) fn params(&self) -> RouteParams<'a> {
        RouteParams::new(
            self.matched.target.as_ref().map_or("", Uri::path),
            self.domain,
            self.path,
            &self.matched.params,
        )
    }

    /// Returns the model field each capture names, as `slug` in
    /// `{post:slug}`, in the order of [`Self::params`].
    pub(crate) fn fields(&self) -> impl Iterator<Item = Option<&'a str>> {
        self.domain
            .iter()
            .chain(self.path)
            .map(|capture| capture.field.as_deref())
    }

    /// Returns which nested model bindings are scoped to their parents.
    #[inline]
    pub(crate) fn scoped_bindings(&self) -> ScopedBindings {
        self.scoped_bindings
    }

    /// Deserializes one capture by name, as [`CurrentRoute::param`] does.
    pub(crate) fn param<T: DeserializeOwned>(&self, name: &str) -> Result<T, ParamError> {
        let value = self
            .params()
            .find_map(|(capture, value)| (capture == name).then_some(value))
            .ok_or_else(|| ParamError::Missing { name: name.to_owned() })?;
        T::deserialize(Scalar(value)).map_err(|error| match error.kind() {
            ErrorKind::Value => ParamError::Invalid {
                name: name.to_owned(),
                message: error.to_string(),
            },
            ErrorKind::Shape => ParamError::Mismatch {
                name: name.to_owned(),
                ty: type_name::<T>(),
                message: error.to_string(),
            },
        })
    }

    /// Deserializes all captures into `T`, as [`CurrentRoute::params_as`] does.
    pub(crate) fn params_as<T: DeserializeOwned>(&self) -> Result<T, ParamsError> {
        T::deserialize(Pairs(self.params())).map_err(|error| ParamsError::deserialize::<T>(&error))
    }
}

/// The route selected for the current request.
///
/// Obtain it from [`crate::context::Context::route`]. It is available to route
/// middleware and the controller once the request is routed, and is absent
/// for the fallback, unmatched requests, and work that isn't a request.
///
/// ```rust
/// use kavi::{Error, context, dispatch::controller};
/// use kavi::http::Request;
///
/// #[controller]
/// async fn show(request: &mut Request) -> Result<String, Error> {
///     let cx = context::current()?;
///     let route = cx.route().expect("controllers run on a routed request");
///     let id: u64 = route.param("id")?;
///     Ok(format!("{} for {id}", route.path()))
/// }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct CurrentRoute<'a> {
    info: &'a RouteInfo,
    matched: &'a Matched,
}

impl<'a> CurrentRoute<'a> {
    #[inline]
    pub(crate) fn new(info: &'a RouteInfo, matched: &'a Matched) -> Self {
        Self { info, matched }
    }

    /// Returns the route's full pattern, such as `/posts/{post}`.
    #[inline]
    pub fn path(&self) -> &'a str {
        self.info.path()
    }

    /// Returns the route's compiled pattern.
    #[inline]
    pub fn pattern(&self) -> &'a Pattern {
        self.info.pattern()
    }

    /// Returns the host pattern of the route's group, when it has one.
    #[inline]
    pub fn domain(&self) -> Option<&'a Domain> {
        self.info.domain()
    }

    /// Returns the path of the controller handling the route, for diagnostics.
    #[inline]
    pub fn handler(&self) -> &'static str {
        self.info.handler()
    }

    /// Returns whether `controller` handles the route, as in `route.is(posts::show)`.
    #[inline]
    pub fn is<C: Controller>(&self, controller: C) -> bool {
        self.info.is(controller)
    }

    /// Returns where the route was registered.
    #[inline]
    pub fn location(&self) -> &'static Location<'static> {
        self.info.location()
    }

    /// Returns the route file the route was declared in, as
    /// [`RouteInfo::file`] does.
    #[inline]
    pub fn file(&self) -> Option<super::RouteFile> {
        self.info.file()
    }

    /// Returns the route's head metadata, with its groups' beneath it.
    #[cfg(feature = "views")]
    #[inline]
    pub(crate) fn head(&self) -> Option<&'a crate::view::head::Head> {
        self.info.head()
    }

    /// Returns the route's catalog entry.
    #[inline]
    pub fn info(&self) -> &'a RouteInfo {
        self.info
    }

    /// Returns the decoded captures: the domain's, then the path's.
    ///
    /// Values are those of the request target as it was routed, even if
    /// middleware has since changed the request's URI. A trailing optional
    /// parameter the request left out is not yielded.
    #[inline]
    pub fn params(&self) -> RouteParams<'a> {
        self.captured().params()
    }

    /// Deserializes one capture by name.
    ///
    /// # Errors
    /// Returns [`ParamError::Missing`] when the route has no such capture or
    /// the request left the optional capture out, [`ParamError::Invalid`] when
    /// the value doesn't parse, or [`ParamError::Mismatch`] when `T` can't
    /// hold one value.
    #[inline]
    pub fn param<T: DeserializeOwned>(&self, name: &str) -> Result<T, ParamError> {
        self.captured().param(name)
    }

    /// Deserializes all captures into `T`: one value, a tuple in capture
    /// order, or a struct whose fields name the captures.
    ///
    /// # Errors
    /// Returns [`ParamsError::Invalid`] when a value doesn't parse, or
    /// [`ParamsError::Mismatch`] when the captures don't fit `T`.
    #[inline]
    pub fn params_as<T: DeserializeOwned>(&self) -> Result<T, ParamsError> {
        self.captured().params_as()
    }

    #[inline]
    fn captured(&self) -> Captured<'a> {
        Captured::new(
            self.info.domain.as_ref(),
            &self.info.pattern,
            self.info.scoped_bindings,
            self.matched,
        )
    }
}
