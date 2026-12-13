//! Text transforms that apply whenever input is read.

use std::{borrow::Cow, cell::RefCell, rc::Rc};

use super::path::Chain;
use crate::context;

/// One registered transform: the field's path and its text in, the new text or null out.
pub(crate) type Transform = Rc<dyn Fn(&str, String) -> Option<String>>;

/// The transforms registered for a unit of work, kept in its context.
#[derive(Default)]
struct Registered(RefCell<Vec<Transform>>);

/// Registers a transform for the current unit of work.
///
/// Outside every unit of work there's no input to transform, so it's dropped.
pub(crate) fn register(transform: Transform) {
    if let Some(context) = context::installed() {
        context
            .get_or_insert_with(Registered::default)
            .0
            .borrow_mut()
            .push(transform);
    }
}

/// The transforms that apply to text read now, in registration order.
#[derive(Clone, Default)]
pub(crate) struct Transforms(Rc<[Transform]>);

impl Transforms {
    /// Returns the current unit of work's transforms.
    pub(crate) fn current() -> Self {
        context::installed()
            .and_then(|context| context.get::<Registered>())
            .map(|registered| Self(registered.0.borrow().iter().cloned().collect()))
            .unwrap_or_default()
    }

    /// Runs every transform over the text at `chain`, stopping at the first that makes it null.
    pub(crate) fn apply<'t>(&self, chain: &Chain<'_>, text: Cow<'t, str>) -> Option<Cow<'t, str>> {
        if self.0.is_empty() {
            return Some(text);
        }
        let path = chain.render(None);
        let mut text = text.into_owned();
        for transform in self.0.iter() {
            text = transform(&path, text)?;
        }
        Some(Cow::Owned(text))
    }

    /// Returns whether any transform is registered.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
