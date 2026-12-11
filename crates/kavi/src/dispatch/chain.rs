use std::{any::TypeId, rc::Rc};

use super::{ErasedMiddleware, MiddlewareFactory};
use crate::{routing::MissingService, services::Services};

/// A worker's bound middleware, shared by the chains that index into it.
///
/// Every scope's middleware is bound once, then each chain lists the indexes
/// it runs, outermost first.
#[derive(Default)]
pub(crate) struct Chains {
    middleware: Vec<Box<dyn ErasedMiddleware>>,
    types: Vec<TypeId>,
}

impl Chains {
    /// Binds `factories` and appends them to `chain`, inside what it already runs.
    ///
    /// An exclusive middleware replaces every instance of its type further
    /// out, so the setting closest to the route wins. Middleware whose
    /// services are missing are recorded and left out.
    pub(crate) fn extend(
        &mut self,
        chain: &mut Vec<usize>,
        factories: impl IntoIterator<Item = MiddlewareFactory>,
        services: &Rc<Services>,
        missing: &mut Vec<MissingService>,
    ) {
        for factory in factories {
            let (type_id, exclusive) = (factory.type_id(), factory.exclusive());
            let Some(middleware) = factory.bind(services, missing) else {
                continue;
            };
            if exclusive {
                chain.retain(|&id| self.types[id] != type_id);
            }
            chain.push(self.middleware.len());
            self.middleware.push(middleware);
            self.types.push(type_id);
        }
    }

    pub(crate) fn into_middleware(self) -> Vec<Box<dyn ErasedMiddleware>> {
        self.middleware
    }
}
