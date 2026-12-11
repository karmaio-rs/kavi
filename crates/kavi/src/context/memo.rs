//! Keys for computations memoized in a context.

use std::{
    any::{Any, TypeId},
    hash::{Hash, Hasher},
    rc::Rc,
};

use karmaio::sync::local::OnceCell;

use crate::Error;

/// The remembered outcome of one memoized computation.
pub(super) type Memo = Result<Rc<dyn Any>, Error>;

/// A memoized computation's cell, shared by every caller waiting on it.
pub(super) type MemoCell = Rc<OnceCell<Memo>>;

/// Identifies one memoized computation: its output type and an optional key.
///
/// Keys are compared by value, never only by hash, so distinct keys of the
/// same output type always get distinct computations.
pub(super) struct MemoKey {
    output: TypeId,
    key: Option<Box<dyn DynKey>>,
}

impl MemoKey {
    pub(super) fn new<T: 'static>() -> Self {
        Self {
            output: TypeId::of::<T>(),
            key: None,
        }
    }

    pub(super) fn with<T: 'static, K: Hash + Eq + 'static>(key: K) -> Self {
        Self {
            output: TypeId::of::<T>(),
            key: Some(Box::new(key)),
        }
    }
}

impl PartialEq for MemoKey {
    fn eq(&self, other: &Self) -> bool {
        self.output == other.output
            && match (&self.key, &other.key) {
                (None, None) => true,
                (Some(key), Some(other)) => key.dyn_eq(other.as_any()),
                _ => false,
            }
    }
}

impl Eq for MemoKey {}

impl Hash for MemoKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.output.hash(state);
        if let Some(key) = &self.key {
            key.as_any().type_id().hash(state);
            key.dyn_hash(state);
        }
    }
}

/// A hashable, comparable key whose type is erased.
trait DynKey {
    fn as_any(&self) -> &dyn Any;
    fn dyn_eq(&self, other: &dyn Any) -> bool;
    fn dyn_hash(&self, state: &mut dyn Hasher);
}

impl<K: Hash + Eq + 'static> DynKey for K {
    #[inline]
    fn as_any(&self) -> &dyn Any {
        self
    }

    #[inline]
    fn dyn_eq(&self, other: &dyn Any) -> bool {
        other.downcast_ref::<K>().is_some_and(|other| self == other)
    }

    #[inline]
    fn dyn_hash(&self, mut state: &mut dyn Hasher) {
        self.hash(&mut state);
    }
}
