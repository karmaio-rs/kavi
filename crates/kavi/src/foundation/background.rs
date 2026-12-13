use std::{
    cell::{Cell, RefCell},
    future::Future,
    time::Instant,
};

use karmaio::runtime::JoinSet;

use crate::{Error, http::StatusCode};

/// A worker's best-effort background work, admitted until shutdown begins.
///
/// Finished tasks are reaped whenever new work is admitted, so the set holds
/// only work that may still be running.
#[derive(Default)]
pub(crate) struct Background {
    tasks: RefCell<JoinSet<()>>,
    stopping: Cell<bool>,
}

impl Background {
    /// Spawns `future` on the current worker and tracks it.
    ///
    /// # Errors
    /// Returns a `503 Service Unavailable` once shutdown has begun.
    pub(crate) fn spawn(&self, future: impl Future<Output = ()> + 'static) -> Result<(), Error> {
        if self.stopping.get() {
            return Err(Error::status(StatusCode::SERVICE_UNAVAILABLE)
                .context("the application is shutting down and accepts no new background work"));
        }
        let mut tasks = self.tasks.borrow_mut();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(future);
        Ok(())
    }

    /// Stops admitting work, waits for running work until `deadline`, then
    /// cancels whatever is still running.
    pub(crate) async fn drain(&self, deadline: Instant) {
        self.stopping.set(true);
        // Admission is closed, so the set can leave the cell while this waits.
        let mut tasks = self.tasks.replace(JoinSet::new());
        let settled = karmaio::time::timeout_at(deadline, async { while tasks.join_next().await.is_some() {} }).await;
        if settled.is_err() {
            tracing::warn!(
                remaining = tasks.len(),
                "background work was still running at the shutdown deadline and was cancelled"
            );
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        }
    }

    /// Stops admitting work without waiting.
    #[inline]
    pub(crate) fn close(&self) {
        self.stopping.set(true);
    }
}
