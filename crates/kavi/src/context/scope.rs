//! Installs a context around each poll of a future.
//!
//! The current context lives in a worker-local `thread_local!`. A future runs
//! inside a context by installing it before each poll and restoring the
//! previous value afterwards, including when the poll unwinds. Nothing is
//! installed between polls, so other tasks on the worker see their own context.

use std::{
    cell::RefCell,
    future::{Future, poll_fn},
    pin::pin,
    rc::Rc,
};

use super::Context;

thread_local! {
    static CURRENT: RefCell<Option<Rc<Context>>> = const { RefCell::new(None) };
}

/// Returns the context installed for the current poll, if any.
pub(crate) fn installed() -> Option<Rc<Context>> {
    CURRENT.with_borrow(Clone::clone)
}

/// Restores the previously installed context when dropped.
struct Entered {
    previous: Option<Rc<Context>>,
}

impl Entered {
    fn enter(context: &Rc<Context>) -> Self {
        let previous = CURRENT.with_borrow_mut(|current| current.replace(Rc::clone(context)));
        Self { previous }
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CURRENT.with_borrow_mut(|current| *current = previous);
    }
}

/// Runs `f` with `context` installed, restoring the previous context afterwards.
pub(crate) fn sync<R>(context: &Rc<Context>, f: impl FnOnce() -> R) -> R {
    let _entered = Entered::enter(context);
    f()
}

/// Runs a future with `context` installed around each of its polls.
///
/// A context installed by an inner call takes precedence while that call is
/// polled, and the outer context is restored afterwards. The future is pinned
/// locally, so it needs neither `Unpin` nor an allocation.
pub(crate) async fn within<F: Future>(context: &Rc<Context>, future: F) -> F::Output {
    let mut future = pin!(future);
    poll_fn(|cx| {
        let _entered = Entered::enter(context);
        future.as_mut().poll(cx)
    })
    .await
}
