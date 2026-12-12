use std::{
    any::{TypeId, type_name},
    panic::Location,
    rc::Rc,
};

use super::{Controller, DispatchFuture, ErasedController, ErasedMiddleware, Middleware, Next};
use crate::{
    http::{Request, response::complete},
    routing::MissingService,
    services::{Dependencies, Requirement, Services},
};

/// A registered controller or middleware, waiting for the worker's registry.
///
/// Its requirements are known when it is registered; binding resolves each
/// one to a key in the registry and records any that are missing.
pub(crate) struct Deferred<T: ?Sized> {
    name: &'static str,
    requirements: &'static [Requirement],
    type_id: TypeId,
    exclusive: bool,
    location: &'static Location<'static>,
    bind: Bind<T>,
}

/// Binds a handler to the registry and its requirements' keys.
type Bind<T> = Box<dyn FnOnce(Rc<Services>, Box<[usize]>) -> Box<T>>;

/// Registration retains the controller; building the router binds it to the registry.
pub(crate) type ControllerFactory = Deferred<dyn ErasedController>;
/// Middleware uses the same deferred binding as controllers.
pub(crate) type MiddlewareFactory = Deferred<dyn ErasedMiddleware>;

#[track_caller]
pub(crate) fn defer_controller<C: Controller>(handler: C) -> ControllerFactory {
    Deferred {
        name: handler.name(),
        requirements: C::REQUIREMENTS,
        type_id: TypeId::of::<C>(),
        exclusive: false,
        location: Location::caller(),
        bind: Box::new(move |services, keys| {
            Box::new(Bound {
                handler,
                services,
                keys,
            })
        }),
    }
}

#[track_caller]
pub(crate) fn defer_middleware<M: Middleware>(handler: M) -> MiddlewareFactory {
    Deferred {
        name: handler.name(),
        requirements: M::REQUIREMENTS,
        type_id: TypeId::of::<M>(),
        exclusive: M::EXCLUSIVE,
        location: Location::caller(),
        bind: Box::new(move |services, keys| {
            Box::new(Bound {
                handler,
                services,
                keys,
            })
        }),
    }
}

impl<T: ?Sized> Deferred<T> {
    /// Identifies the handler's type, so URLs can be generated from it.
    #[inline]
    pub(crate) fn type_id(&self) -> TypeId {
        self.type_id
    }

    /// Names the handler in diagnostics.
    #[inline]
    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    /// Whether only the instance closest to the route runs.
    #[inline]
    pub(crate) fn exclusive(&self) -> bool {
        self.exclusive
    }

    /// Resolves every requirement to a key, or records each missing one.
    pub(crate) fn bind(self, services: &Rc<Services>, missing: &mut Vec<MissingService>) -> Option<Box<T>> {
        let mut keys = Vec::with_capacity(self.requirements.len());
        let before = missing.len();
        for (position, requirement) in self.requirements.iter().enumerate() {
            match services.key(requirement.type_id()) {
                Some(key) => keys.push(key),
                // A type declared twice is reported once.
                None if self.requirements[..position].contains(requirement) => {}
                None => missing.push(MissingService {
                    handler: self.name,
                    service: requirement.type_name(),
                    location: self.location,
                }),
            }
        }
        (missing.len() == before).then(|| (self.bind)(Rc::clone(services), keys.into_boxed_slice()))
    }
}

struct Bound<T> {
    handler: T,
    services: Rc<Services>,
    keys: Box<[usize]>,
}

// Each call completes a returned response that waits for the request, such
// as a file, while the request is still in hand.
impl<T: Controller> ErasedController for Bound<T> {
    #[inline]
    fn call<'r>(&'r self, request: &'r mut Request) -> DispatchFuture<'r> {
        Box::pin(async move {
            let outcome = self
                .handler
                .handle(request, Dependencies::new(&self.services, &self.keys))
                .await;
            complete(outcome, request).await
        })
    }
}

impl<T: Middleware> ErasedMiddleware for Bound<T> {
    #[inline]
    fn call<'r>(&'r self, request: &'r mut Request, next: Next<'r>) -> DispatchFuture<'r> {
        Box::pin(async move {
            let outcome = self
                .handler
                .handle(request, next, Dependencies::new(&self.services, &self.keys))
                .await;
            complete(outcome, request).await
        })
    }
}

/// The name of a handler type, for diagnostics.
#[inline]
pub(crate) fn handler_name<T: ?Sized>() -> &'static str {
    type_name::<T>()
}
