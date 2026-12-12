use std::{any::TypeId, rc::Rc};

use super::{ErasedMiddleware, MiddlewareFactory};
use crate::{routing::MissingService, services::Services};

/// A worker's bound middleware, shared by the chains that index into it.
///
/// Every scope's middleware is bound once, then each chain lists the indexes
/// it runs, outermost first. Middleware a scope shares among several routes,
/// such as a resource's middleware for some of its actions, is bound once and
/// appended to each of their chains.
#[derive(Default)]
pub(crate) struct Chains {
    middleware: Vec<Box<dyn ErasedMiddleware>>,
    entries: Vec<Entry>,
}

/// What a chain needs to know about a bound middleware.
#[derive(Clone, Copy)]
struct Entry {
    type_id: TypeId,
    exclusive: bool,
    name: &'static str,
}

impl Chains {
    /// Binds `factories` and returns their indexes, in order.
    ///
    /// Middleware whose services are missing are recorded and left out.
    pub(crate) fn bind(
        &mut self,
        factories: impl IntoIterator<Item = MiddlewareFactory>,
        services: &Rc<Services>,
        missing: &mut Vec<MissingService>,
    ) -> Vec<usize> {
        let factories = factories.into_iter();
        let mut ids = Vec::with_capacity(factories.size_hint().0);
        for factory in factories {
            let entry = Entry {
                type_id: factory.type_id(),
                exclusive: factory.exclusive(),
                name: factory.name(),
            };
            let Some(middleware) = factory.bind(services, missing) else {
                continue;
            };
            ids.push(self.middleware.len());
            self.middleware.push(middleware);
            self.entries.push(entry);
        }
        ids
    }

    /// Appends bound middleware to `chain`, inside what it already runs.
    ///
    /// An exclusive middleware replaces every instance of its type further
    /// out, so the setting closest to the route wins.
    pub(crate) fn append(&self, chain: &mut Vec<usize>, ids: &[usize]) {
        for &id in ids {
            let entry = self.entries[id];
            if entry.exclusive {
                chain.retain(|&prior| self.entries[prior].type_id != entry.type_id);
            }
            chain.push(id);
        }
    }

    /// Binds `factories` and appends them to `chain`, inside what it already runs.
    pub(crate) fn extend(
        &mut self,
        chain: &mut Vec<usize>,
        factories: impl IntoIterator<Item = MiddlewareFactory>,
        services: &Rc<Services>,
        missing: &mut Vec<MissingService>,
    ) {
        let ids = self.bind(factories, services, missing);
        self.append(chain, &ids);
    }

    /// Removes every middleware of one type from `chain`.
    pub(crate) fn exclude(&self, chain: &mut Vec<usize>, type_id: TypeId) {
        chain.retain(|&id| self.entries[id].type_id != type_id);
    }

    /// Names a chain's middleware, outermost first, for diagnostics.
    pub(crate) fn names(&self, chain: &[usize]) -> Vec<&'static str> {
        chain.iter().map(|&id| self.entries[id].name).collect()
    }

    pub(crate) fn into_middleware(self) -> Vec<Box<dyn ErasedMiddleware>> {
        self.middleware
    }
}
