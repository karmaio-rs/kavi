use std::{any::TypeId, fmt, panic::Location};

use super::{
    ParamFields, ParamsKind, PatternError, RouteProblem, Router,
    route::{
        ConstraintSpec, MiddlewareOp, RouteDeclaration, RouteHead, ScopedBindings, Target, constraint_helpers,
        set_constraint,
    },
    router::{Compiler, Inherited},
};
use crate::{
    dispatch::{Controller, ControllerFactory, IntoMiddleware, Middleware, defer_controller},
    http::Method,
    support::inflect,
};

/// One of a resource's conventional actions. The table lists each action's
/// method and path, both for a resource such as `photos` and for a
/// [single](ResourceRoutes::single) resource such as `profile`.
///
/// | Action | Method | Path | Single path |
/// | --- | --- | --- | --- |
/// | `Index` | `GET` | `/photos` | |
/// | `Create` | `GET` | `/photos/create` | `/profile/create` |
/// | `Store` | `POST` | `/photos` | `/profile` |
/// | `Show` | `GET` | `/photos/{photo}` | `/profile` |
/// | `Edit` | `GET` | `/photos/{photo}/edit` | `/profile/edit` |
/// | `Update` | `PUT`, `PATCH` | `/photos/{photo}` | `/profile` |
/// | `Destroy` | `DELETE` | `/photos/{photo}` | `/profile` |
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// Lists the resources.
    Index,
    /// Shows the form for creating a resource.
    Create,
    /// Stores a new resource.
    Store,
    /// Shows a resource.
    Show,
    /// Shows the form for editing a resource.
    Edit,
    /// Updates a resource.
    Update,
    /// Deletes a resource.
    Destroy,
}

impl Action {
    fn methods(self) -> Vec<Method> {
        match self {
            Self::Index | Self::Create | Self::Show | Self::Edit => vec![Method::GET],
            Self::Store => vec![Method::POST],
            Self::Update => vec![Method::PUT, Method::PATCH],
            Self::Destroy => vec![Method::DELETE],
        }
    }

    /// Whether the action is on one existing item, whose path names it.
    const fn is_member(self) -> bool {
        matches!(self, Self::Show | Self::Edit | Self::Update | Self::Destroy)
    }

    const fn suffix(self) -> &'static str {
        match self {
            Self::Create => "/create",
            Self::Edit => "/edit",
            _ => "",
        }
    }
}

/// One action or several, for the [`ResourceRoutes`] methods that take
/// actions, such as `Action::Show` or `[Action::Show, Action::Update]`.
pub trait Actions {
    /// The actions, in the order given.
    fn into_actions(self) -> Vec<Action>;
}

impl Actions for Action {
    #[inline]
    fn into_actions(self) -> Vec<Action> {
        vec![self]
    }
}

impl<const N: usize> Actions for [Action; N] {
    #[inline]
    fn into_actions(self) -> Vec<Action> {
        self.to_vec()
    }
}

impl Actions for &[Action] {
    #[inline]
    fn into_actions(self) -> Vec<Action> {
        self.to_vec()
    }
}

/// A resource's controllers, one for each action it handles, for [`Router::resource`].
///
/// The [`super::resource!`] macro builds a `Resource` from a module's
/// controllers named after their actions. For controllers with other names,
/// build one yourself. If an action is set twice, the later controller wins:
///
/// ```rust
/// use kavi::{dispatch::controller, routing::{Resource, Router}};
/// use kavi::http::Request;
///
/// #[controller]
/// async fn list_photos(_request: &mut Request) -> &'static str {
///     "Photos"
/// }
///
/// fn routes(route: &mut Router) {
///     route.resource("photos", Resource::new().index(list_photos));
/// }
/// ```
#[derive(Default)]
#[must_use = "a resource does nothing until it's registered with `route.resource(..)`"]
pub struct Resource {
    actions: Vec<ResourceAction>,
}

struct ResourceAction {
    action: Action,
    controller: ControllerFactory,
    params: ParamFields,
    location: &'static Location<'static>,
}

macro_rules! actions {
    ($($name:ident => $action:ident: $description:literal),* $(,)?) => {
        $(
            #[doc = $description]
            #[track_caller]
            pub fn $name<C: Controller>(self, controller: C) -> Self {
                self.action(Action::$action, controller)
            }
        )*
    };
}

impl Resource {
    /// Creates a resource with no actions yet.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the controller for an action, replacing an earlier one.
    #[track_caller]
    pub fn action<C: Controller>(mut self, action: Action, controller: C) -> Self {
        self.actions.retain(|existing| existing.action != action);
        self.actions.push(ResourceAction {
            action,
            controller: defer_controller(controller),
            params: <C::Params as ParamsKind>::fields(),
            location: Location::caller(),
        });
        self
    }

    actions! {
        index => Index: "Handles listing the resources: `GET /photos`.",
        create => Create: "Handles showing the form for a new resource: `GET /photos/create`.",
        store => Store: "Handles storing a new resource: `POST /photos`.",
        show => Show: "Handles showing a resource: `GET /photos/{photo}`.",
        edit => Edit: "Handles showing the form for editing a resource: `GET /photos/{photo}/edit`.",
        update => Update: "Handles updating a resource: `PUT` and `PATCH /photos/{photo}`.",
        destroy => Destroy: "Handles deleting a resource: `DELETE /photos/{photo}`.",
    }
}

impl fmt::Debug for Resource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_list()
            .entries(self.actions.iter().map(|action| action.action))
            .finish()
    }
}

/// A resource's routes, from [`Router::resource`] and [`super::resource!`],
/// for configuring them further.
///
/// The routes are registered when this value drops, at the end of the
/// statement that registers the resource:
///
/// ```rust
/// use kavi::{dispatch::{controller, middleware}, routing::{Action, Router, resource}};
/// use kavi::{Error, dispatch::Next, http::{Request, Response}};
///
/// #[middleware]
/// async fn authenticate(request: &mut Request, next: Next<'_>) -> Result<Response, Error> {
///     next.try_run(request).await
/// }
///
/// mod photos {
///     pub mod comments {
///         use kavi::{dispatch::controller, http::Request};
///
///         #[controller]
///         pub async fn index(_request: &mut Request) -> &'static str { "Comments" }
///         #[controller]
///         pub async fn store(_request: &mut Request) -> &'static str { "Stored" }
///         #[controller]
///         pub async fn show(_request: &mut Request) -> &'static str { "A comment" }
///         #[controller]
///         pub async fn destroy(_request: &mut Request) -> &'static str { "Deleted" }
///     }
/// }
///
/// fn routes(route: &mut Router) {
///     resource!(photos::comments)
///         .shallow()
///         .middleware_for([Action::Store, Action::Destroy], authenticate);
/// }
/// ```
pub struct ResourceRoutes<'a> {
    router: &'a mut Router,
    declaration: Option<ResourceDeclaration>,
}

/// A resource's routes and settings, until the router compiles them.
pub(super) struct ResourceDeclaration {
    name: String,
    shape: Shape,
    /// Parameter names that replace a segment's singular, by segment.
    parameters: Vec<(String, String)>,
    actions: Vec<ResourceAction>,
    /// Middleware steps, each for every action or for some of them.
    middleware: Vec<(Option<Vec<Action>>, MiddlewareOp)>,
    constraints: Vec<ConstraintSpec>,
    scoped_bindings: Option<ScopedBindings>,
    head: RouteHead,
    location: &'static Location<'static>,
}

/// How a resource's paths name its item and its parents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// `/photos/{photo}/comments/{comment}`.
    Nested,
    /// `/comments/{comment}` for the actions on one existing comment.
    Shallow,
    /// `/profile`, without an item.
    Single,
}

impl<'a> ResourceRoutes<'a> {
    pub(super) fn new(
        router: &'a mut Router,
        name: &str,
        resource: Resource,
        location: &'static Location<'static>,
    ) -> Self {
        Self {
            router,
            declaration: Some(ResourceDeclaration {
                name: name.trim_matches('/').to_owned(),
                shape: Shape::Nested,
                parameters: Vec::new(),
                actions: resource.actions,
                middleware: Vec::new(),
                constraints: Vec::new(),
                scoped_bindings: None,
                head: RouteHead::default(),
                location,
            }),
        }
    }

    fn declaration(&mut self) -> &mut ResourceDeclaration {
        self.declaration
            .as_mut()
            .expect("a resource is registered only when it drops")
    }

    /// Sets head metadata for every action's route, over its groups' own.
    /// Available with the `views` feature.
    #[cfg(feature = "views")]
    pub fn with_head(&mut self, head: crate::view::head::Head) -> &mut Self {
        let declaration = self.declaration();
        declaration.head = super::route::layer_head(&declaration.head.take(), Some(head));
        self
    }

    /// Adds middleware to every action's route.
    #[track_caller]
    pub fn middleware(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        let step = MiddlewareOp::Add(middleware.into_group().into_entries());
        self.declaration().middleware.push((None, step));
        self
    }

    /// Adds middleware to the routes of some actions, such as
    /// `.middleware_for(Action::Show, authenticate)` or
    /// `.middleware_for([Action::Store, Action::Update], authenticate)`.
    ///
    /// The middleware is bound once and shared by those routes.
    #[track_caller]
    pub fn middleware_for(&mut self, actions: impl Actions, middleware: impl IntoMiddleware) -> &mut Self {
        let step = MiddlewareOp::Add(middleware.into_group().into_entries());
        self.declaration().middleware.push((Some(actions.into_actions()), step));
        self
    }

    /// Opts every action's route out of middleware of type `M`, as
    /// [`super::Route::without_middleware`] does.
    pub fn without_middleware<M: Middleware>(&mut self) -> &mut Self {
        let step = MiddlewareOp::Without(TypeId::of::<M>());
        self.declaration().middleware.push((None, step));
        self
    }

    /// Opts the routes of some actions out of middleware of type `M`.
    pub fn without_middleware_for<M: Middleware>(&mut self, actions: impl Actions) -> &mut Self {
        let step = MiddlewareOp::Without(TypeId::of::<M>());
        self.declaration().middleware.push((Some(actions.into_actions()), step));
        self
    }

    /// Sets or replaces a constraint on a capture of the resource's routes,
    /// such as its item parameter. Routes without the capture are unaffected.
    #[track_caller]
    pub fn constraint(&mut self, name: impl Into<String>, regex: impl Into<String>) -> &mut Self {
        let constraint = ConstraintSpec {
            name: name.into(),
            expression: regex.into(),
            location: Location::caller(),
        };
        set_constraint(&mut self.declaration().constraints, constraint);
        self
    }

    constraint_helpers!(&mut Self);

    /// Scopes every nested model binding of every action's route to its
    /// parent, as [`super::Route::scope_bindings`] does.
    pub fn scope_bindings(&mut self) -> &mut Self {
        self.declaration().scoped_bindings = Some(ScopedBindings::All);
        self
    }

    /// Binds each model of every action's route by its own parameter alone, as
    /// [`super::Route::without_scoped_bindings`] does.
    pub fn without_scoped_bindings(&mut self) -> &mut Self {
        self.declaration().scoped_bindings = Some(ScopedBindings::None);
        self
    }

    /// Names the resource instead of naming it after its module's path. For
    /// example, `.name("photos.comments")` names the comments on a photo, with
    /// paths such as `/photos/{photo}/comments`.
    pub fn name(&mut self, name: &str) -> &mut Self {
        self.declaration().name = name.trim_matches('/').to_owned();
        self
    }

    /// Leaves out some actions, such as `.except(Action::Destroy)` or
    /// `.except([Action::Create, Action::Edit])`.
    pub fn except(&mut self, actions: impl Actions) -> &mut Self {
        let actions = actions.into_actions();
        self.declaration()
            .actions
            .retain(|action| !actions.contains(&action.action));
        self
    }

    /// Makes this a single resource, such as the user's `profile`, whose paths
    /// don't name an item, such as `/profile` and `/profile/edit`. A single
    /// resource can't have an `index` action.
    pub fn single(&mut self) -> &mut Self {
        self.declaration().shape = Shape::Single;
        self
    }

    /// For a nested resource, such as `photos.comments`, registers the actions
    /// on one existing item without the parent in the path: `/comments/{comment}`
    /// rather than `/photos/{photo}/comments/{comment}`. The `index`, `create`,
    /// and `store` actions keep the parent.
    pub fn shallow(&mut self) -> &mut Self {
        let declaration = self.declaration();
        if declaration.shape == Shape::Nested {
            declaration.shape = Shape::Shallow;
        }
        self
    }

    /// Names the parameters of some of the resource's segments, instead of
    /// using each segment's singular. For example,
    /// `.parameters([("users", "admin_user")])` routes `/users/{admin_user}`.
    /// Write a segment as its module name or as its path, such as `blog_posts`
    /// or `blog-posts`. A segment that isn't one of the resource's fails when
    /// the routes are built.
    pub fn parameters<'n>(&mut self, names: impl IntoIterator<Item = (&'n str, &'n str)>) -> &mut Self {
        let declaration = self.declaration();
        for (segment, name) in names {
            let segment = segment.replace('_', "-");
            declaration.parameters.retain(|(prior, _)| *prior != segment);
            declaration.parameters.push((segment, name.to_owned()));
        }
        self
    }
}

impl Drop for ResourceRoutes<'_> {
    fn drop(&mut self) {
        if let Some(declaration) = self.declaration.take() {
            self.router.push_resource(declaration);
        }
    }
}

impl fmt::Debug for ResourceRoutes<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("ResourceRoutes");
        if let Some(declaration) = &self.declaration {
            debug
                .field("name", &declaration.name)
                .field("shape", &declaration.shape)
                .field(
                    "actions",
                    &declaration
                        .actions
                        .iter()
                        .map(|action| action.action)
                        .collect::<Vec<_>>(),
                );
        }
        debug.finish_non_exhaustive()
    }
}

impl ResourceDeclaration {
    /// Expands the resource into routes, binding its middleware once.
    pub(super) fn compile(self, compiler: &mut Compiler<'_>, scope: &Inherited<'_>) {
        if let Some(problem) = self.problem() {
            compiler.problem(problem);
            return;
        }
        let paths: Vec<_> = self.actions.iter().map(|action| self.path(action.action)).collect();
        let Self {
            name,
            actions,
            middleware,
            constraints,
            scoped_bindings,
            mut head,
            location,
            ..
        } = self;
        if let Some(problem) = super::route::take_invalid_head(&mut head, &name, location) {
            compiler.problem(problem);
        }
        let steps: Vec<_> = middleware
            .into_iter()
            .map(|(actions, step)| {
                let step = match step {
                    MiddlewareOp::Add(factories) => Step::Run(compiler.bind(factories)),
                    MiddlewareOp::Without(type_id) => Step::Without(type_id),
                };
                (actions, step)
            })
            .collect();

        for constraint in &constraints {
            let known =
                scope.captures.contains(&constraint.name) || paths.iter().any(|path| captures(path, &constraint.name));
            if !known {
                compiler.problem(RouteProblem::Pattern {
                    path: name.clone(),
                    location: constraint.location,
                    source: PatternError::UnknownCapture {
                        name: constraint.name.clone(),
                    },
                });
            }
        }

        for (action, path) in actions.into_iter().zip(paths) {
            let mut chain = scope.chain.to_vec();
            for (actions, step) in &steps {
                if actions
                    .as_ref()
                    .is_some_and(|actions| !actions.contains(&action.action))
                {
                    continue;
                }
                match step {
                    Step::Run(ids) => compiler.chains().append(&mut chain, ids),
                    Step::Without(type_id) => compiler.chains().exclude(&mut chain, *type_id),
                }
            }
            let constraints = constraints
                .iter()
                .filter(|constraint| captures(&path, &constraint.name) || scope.captures.contains(&constraint.name))
                .cloned()
                .collect();
            let declaration = RouteDeclaration {
                path,
                methods: action.action.methods(),
                controller: action.controller,
                params: action.params,
                target: Target::Controller,
                fallback: false,
                constraints,
                middleware: Vec::new(),
                scoped_bindings,
                head: head.clone(),
                location: action.location,
            };
            compiler.add_route(declaration, chain, scope);
        }
    }

    /// Why the resource can't be registered, if it can't.
    fn problem(&self) -> Option<RouteProblem> {
        let name = &self.name;
        let invalid = |reason| {
            Some(RouteProblem::InvalidResource {
                name: name.clone(),
                location: self.location,
                reason,
            })
        };
        if name.is_empty()
            || self
                .segments()
                .any(|segment| segment.is_empty() || segment.contains(['/', '{', '}', '?', '*', ':']))
        {
            return invalid("name a resource like `photos`, or `photos.comments` for a nested resource".into());
        }
        if self.shape == Shape::Single && self.actions.iter().any(|action| action.action == Action::Index) {
            return invalid(
                "a single resource can't have an `index` action, since there's only one; leave it out with `.except(Action::Index)`"
                    .into(),
            );
        }
        let unknown = self
            .parameters
            .iter()
            .find(|(segment, _)| !self.segments().any(|known| known.replace('_', "-") == *segment))?;
        invalid(format!(
            "`{}` isn't a segment of the resource, so `.parameters(..)` can't name its parameter",
            unknown.0
        ))
    }

    fn segments(&self) -> impl Iterator<Item = &str> {
        self.name.split('.')
    }

    /// The path of an action, relative to the enclosing groups' prefix.
    fn path(&self, action: Action) -> String {
        let segments: Vec<&str> = self.segments().collect();
        let Some((last, parents)) = segments.split_last() else {
            return String::new();
        };
        let mut path = String::new();
        if !(self.shape == Shape::Shallow && action.is_member()) {
            for parent in parents {
                path.push_str(&format!("/{parent}/{{{}}}", self.parameter(parent)));
            }
        }
        path.push('/');
        path.push_str(last);
        if action.is_member() && self.shape != Shape::Single {
            path.push_str(&format!("/{{{}}}", self.parameter(last)));
        }
        path.push_str(action.suffix());
        path
    }

    /// The parameter naming one item of a segment: its singular, unless renamed.
    fn parameter(&self, segment: &str) -> String {
        let key = segment.replace('_', "-");
        self.parameters.iter().find(|(renamed, _)| *renamed == key).map_or_else(
            || inflect::singular(segment).replace('-', "_"),
            |(_, name)| name.clone(),
        )
    }
}

/// A resource middleware step, with its middleware bound.
enum Step {
    Run(Vec<usize>),
    Without(TypeId),
}

/// Whether a generated resource path captures `name`.
fn captures(path: &str, name: &str) -> bool {
    path.contains(&format!("{{{name}}}"))
}

#[doc(hidden)]
#[derive(Debug)]
pub struct __Missing;

#[doc(hidden)]
#[derive(Debug)]
pub struct __Probe<T>(pub T);

#[doc(hidden)]
pub trait __SkipAction {
    fn __action(&self, resource: Resource, action: Action) -> Resource;
}

impl __SkipAction for __Probe<__Missing> {
    #[inline]
    fn __action(&self, resource: Resource, _: Action) -> Resource {
        resource
    }
}

#[doc(hidden)]
pub trait __AddAction {
    #[track_caller]
    fn __action(&self, resource: Resource, action: Action) -> Resource;
}

impl<C: Controller + Copy> __AddAction for &__Probe<C> {
    #[track_caller]
    fn __action(&self, resource: Resource, action: Action) -> Resource {
        resource.action(action, self.0)
    }
}
