use std::{any::TypeId, panic::Location};

use super::RouteFile;
use super::{Domain, ParamFields, Pattern};
use crate::{
    dispatch::{Controller, ControllerFactory, IntoMiddleware, Middleware, MiddlewareFactory},
    http::{Method, StatusCode},
};

/// A registered route, for chaining route-specific settings.
///
/// The [`super::Router`] methods that register a route return it. Settings
/// apply to the whole registration, including the implicit HEAD of a GET
/// route. Dropping the handle leaves the route registered.
pub struct Route<'a> {
    pub(super) declaration: &'a mut RouteDeclaration,
}

pub(super) struct RouteDeclaration {
    /// The declared path, relative to the enclosing groups' prefix.
    pub(super) path: String,
    pub(super) methods: Vec<Method>,
    pub(super) controller: ControllerFactory,
    /// The fields the controller's typed parameters require.
    pub(super) params: ParamFields,
    pub(super) target: Target,
    /// Whether this is a fallback for its group's prefix and domain.
    pub(super) fallback: bool,
    pub(super) constraints: Vec<ConstraintSpec>,
    pub(super) middleware: Vec<MiddlewareOp>,
    pub(super) scoped_bindings: Option<ScopedBindings>,
    pub(super) head: RouteHead,
    pub(super) location: &'static Location<'static>,
}

/// A route's or group's head metadata. Without the `views` feature there is
/// none, so declarations name the field the same way either way.
#[cfg(feature = "views")]
pub(super) type RouteHead = Option<crate::view::head::Head>;
#[cfg(not(feature = "views"))]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RouteHead(());

/// Lays an inner declaration's head over the head of its enclosing scope.
#[cfg(feature = "views")]
pub(super) fn layer_head(outer: &RouteHead, inner: RouteHead) -> RouteHead {
    match (outer, inner) {
        (None, inner) => inner,
        (Some(outer), None) => Some(outer.clone()),
        (Some(outer), Some(inner)) => Some(outer.clone().overlay(inner)),
    }
}

#[cfg(not(feature = "views"))]
pub(super) fn layer_head(_outer: &RouteHead, _inner: RouteHead) -> RouteHead {
    RouteHead::default()
}

/// Takes a declared head that can't render, returning the problem and
/// leaving no head, so its routes don't report it again.
#[cfg(feature = "views")]
pub(super) fn take_invalid_head(
    head: &mut RouteHead,
    path: &str,
    location: &'static Location<'static>,
) -> Option<super::RouteProblem> {
    let reason = head.as_ref()?.failure()?.to_owned();
    *head = None;
    Some(super::RouteProblem::Head {
        path: path.to_owned(),
        location,
        reason,
    })
}

#[cfg(not(feature = "views"))]
pub(super) fn take_invalid_head(
    _head: &mut RouteHead,
    _path: &str,
    _location: &'static Location<'static>,
) -> Option<super::RouteProblem> {
    None
}

/// What a route runs, as its catalog entry describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// A controller, which identifies the route for URL generation.
    Controller,
    /// A redirect to another URI.
    Redirect {
        /// The destination URI.
        to: String,
        /// The redirect status.
        status: StatusCode,
    },
    /// A view rendered with the data shared with every view.
    #[cfg(feature = "views")]
    View {
        /// The template's name.
        name: String,
    },
}

/// One step in building a scope's middleware, in the order it was declared.
pub(super) enum MiddlewareOp {
    /// Middleware added inside what the scope already runs.
    Add(Vec<MiddlewareFactory>),
    /// Removes every middleware of a type the scope runs so far, including
    /// middleware inherited from enclosing scopes and application defaults.
    Without(TypeId),
}

/// A capture constraint and where it was declared, for diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConstraintSpec {
    pub(super) name: String,
    pub(super) expression: String,
    pub(super) location: &'static Location<'static>,
}

/// Which nested model bindings of a route must belong to the model of the
/// parameter before them.
///
/// For example, with scoping, `/users/{user}/posts/{post}` finds only the
/// user's posts. Route-model binding reads this setting from
/// [`RouteInfo::scoped_bindings`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ScopedBindings {
    /// Only bindings that name a field, such as `{post:slug}`.
    #[default]
    CustomKeys,
    /// Every nested binding.
    All,
    /// No binding, not even one that names a field.
    None,
}

/// Generates the constraint helpers shared by routes and route groups.
macro_rules! constraint_helpers {
    ($receiver:ty) => {
        /// Constrains a capture to ASCII digits.
        #[track_caller]
        pub fn where_number(self: $receiver, name: impl Into<String>) -> $receiver {
            self.constraint(name, "[0-9]+")
        }

        /// Constrains a capture to ASCII letters.
        #[track_caller]
        pub fn where_alpha(self: $receiver, name: impl Into<String>) -> $receiver {
            self.constraint(name, "[a-zA-Z]+")
        }

        /// Constrains a capture to ASCII letters and digits.
        #[track_caller]
        pub fn where_alphanumeric(self: $receiver, name: impl Into<String>) -> $receiver {
            self.constraint(name, "[a-zA-Z0-9]+")
        }

        /// Constrains a capture to a hyphenated UUID, in either letter case.
        #[track_caller]
        pub fn where_uuid(self: $receiver, name: impl Into<String>) -> $receiver {
            self.constraint(
                name,
                "[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}",
            )
        }

        /// Constrains a capture to a ULID, in either letter case.
        #[track_caller]
        pub fn where_ulid(self: $receiver, name: impl Into<String>) -> $receiver {
            self.constraint(name, "[0-7][0-9a-hjkmnp-tv-zA-HJKMNP-TV-Z]{25}")
        }

        /// Constrains a capture to one of the given values, matched exactly.
        ///
        /// With no values, nothing could match, so the routes fail to build.
        #[track_caller]
        pub fn where_in(
            self: $receiver,
            name: impl Into<String>,
            values: impl IntoIterator<Item = impl AsRef<str>>,
        ) -> $receiver {
            let alternatives: Vec<String> = values
                .into_iter()
                .map(|value| regex::escape(value.as_ref()))
                .collect();
            self.constraint(name, format!("(?:{})", alternatives.join("|")))
        }
    };
}

pub(super) use constraint_helpers;

impl Route<'_> {
    /// Sets head metadata for the route, over its groups' own. A view the
    /// route renders includes it in `{{ head() }}`:
    ///
    /// ```rust,ignore
    /// route.view("/contact", "contact").with_head(Head::new().title("Contact Us"));
    /// ```
    ///
    /// Available with the `views` feature.
    #[cfg(feature = "views")]
    pub fn with_head(&mut self, head: crate::view::head::Head) -> &mut Self {
        self.declaration.head = layer_head(&self.declaration.head.take(), Some(head));
        self
    }

    /// Adds middleware to the route, inside the middleware of its groups.
    ///
    /// It runs only when this route is selected and its captures have been
    /// decoded successfully.
    #[track_caller]
    pub fn middleware(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        self.declaration
            .middleware
            .push(MiddlewareOp::Add(middleware.into_group().into_entries()));
        self
    }

    /// Opts the route out of middleware of type `M`.
    ///
    /// It removes `M` wherever it was added before this call: by the
    /// route's groups, by a route file's middleware group, as an application
    /// default such as `body_limit`, or earlier on this route. Middleware
    /// added after this call still runs. Application middleware, which runs
    /// before routing, is unaffected.
    pub fn without_middleware<M: Middleware>(&mut self) -> &mut Self {
        self.declaration
            .middleware
            .push(MiddlewareOp::Without(TypeId::of::<M>()));
        self
    }

    /// Sets or replaces a capture's full-value Rust regex, including captures
    /// of the groups' prefix and domain.
    ///
    /// Unknown captures and invalid expressions fail when the routes are built.
    #[track_caller]
    pub fn constraint(&mut self, name: impl Into<String>, regex: impl Into<String>) -> &mut Self {
        set_constraint(
            &mut self.declaration.constraints,
            ConstraintSpec {
                name: name.into(),
                expression: regex.into(),
                location: Location::caller(),
            },
        );
        self
    }

    constraint_helpers!(&mut Self);

    /// Scopes every nested model binding to the model of the parameter before
    /// it. By default, only a binding that names a field, such as
    /// `{post:slug}`, is scoped.
    pub fn scope_bindings(&mut self) -> &mut Self {
        self.declaration.scoped_bindings = Some(ScopedBindings::All);
        self
    }

    /// Binds each model by its own parameter alone, even one that names a field.
    pub fn without_scoped_bindings(&mut self) -> &mut Self {
        self.declaration.scoped_bindings = Some(ScopedBindings::None);
        self
    }
}

/// Read-only metadata for one compiled route declaration.
///
/// A multi-method registration and a route with optional parameters each
/// have one catalog entry. Implicit HEAD and fallbacks are not catalog
/// entries. Executable objects remain private.
#[derive(Debug)]
pub struct RouteInfo {
    pub(super) pattern: Pattern,
    pub(super) domain: Option<Domain>,
    pub(super) methods: Vec<Method>,
    pub(super) handler: TypeId,
    pub(super) handler_name: &'static str,
    pub(super) target: Target,
    pub(super) middleware: Box<[&'static str]>,
    pub(super) scoped_bindings: ScopedBindings,
    pub(super) file: Option<RouteFile>,
    #[cfg_attr(
        not(feature = "views"),
        expect(dead_code, reason = "a route has no head without views")
    )]
    pub(super) head: RouteHead,
    pub(super) location: &'static Location<'static>,
}

/// What a route runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouteTarget<'a> {
    /// A controller, named by its path.
    Controller(&'static str),
    /// A redirect to another URI with a status.
    Redirect {
        /// The destination URI.
        to: &'a str,
        /// The redirect status.
        status: StatusCode,
    },
    /// A view, named by its template.
    #[cfg(feature = "views")]
    View(&'a str),
}

impl RouteInfo {
    /// Returns the URI-ready matching pattern, including group prefixes.
    #[inline]
    pub fn path(&self) -> &str {
        self.pattern.as_str()
    }

    /// Returns the full mounted pattern and its final constraints.
    #[inline]
    pub fn pattern(&self) -> &Pattern {
        &self.pattern
    }

    /// Returns the host pattern of the route's group, when it has one.
    #[inline]
    pub fn domain(&self) -> Option<&Domain> {
        self.domain.as_ref()
    }

    /// Returns explicitly registered methods in registration order.
    #[inline]
    pub fn methods(&self) -> &[Method] {
        &self.methods
    }

    /// Returns what the route runs.
    #[inline]
    pub fn target(&self) -> RouteTarget<'_> {
        match &self.target {
            Target::Controller => RouteTarget::Controller(self.handler_name),
            Target::Redirect { to, status } => RouteTarget::Redirect { to, status: *status },
            #[cfg(feature = "views")]
            Target::View { name } => RouteTarget::View(name),
        }
    }

    /// Returns the path of the controller that handles the route, for diagnostics.
    #[inline]
    pub fn handler(&self) -> &'static str {
        self.handler_name
    }

    /// Returns whether `controller` handles this route, as in `route.is(posts::show)`.
    #[inline]
    pub fn is<C: Controller>(&self, _: C) -> bool {
        self.handler == TypeId::of::<C>()
    }

    /// Returns the paths of the route's middleware, outermost first.
    ///
    /// Application middleware, which runs before routing, is not listed.
    #[inline]
    pub fn middleware(&self) -> &[&'static str] {
        &self.middleware
    }

    /// Returns which nested model bindings are scoped to their parents.
    #[inline]
    pub fn scoped_bindings(&self) -> ScopedBindings {
        self.scoped_bindings
    }

    /// Returns the route's head metadata, with its groups' beneath it.
    #[cfg(feature = "views")]
    #[inline]
    pub(crate) fn head(&self) -> Option<&crate::view::head::Head> {
        self.head.as_ref()
    }

    /// Returns the route file the route was declared in, when it was declared
    /// in the `web` or `api` file of [`super::Routing`].
    #[inline]
    pub fn file(&self) -> Option<RouteFile> {
        self.file
    }

    /// Returns the source location where the route was registered.
    #[inline]
    pub fn location(&self) -> &'static Location<'static> {
        self.location
    }
}

/// Adds a constraint, replacing an earlier one for the same capture in place.
pub(super) fn set_constraint(constraints: &mut Vec<ConstraintSpec>, constraint: ConstraintSpec) {
    match constraints.iter_mut().find(|prior| prior.name == constraint.name) {
        Some(prior) => *prior = constraint,
        None => constraints.push(constraint),
    }
}
