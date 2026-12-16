use std::{cell::RefCell, future::Future, time::Instant};

use karmaio::{runtime::JoinSet, sync::local::watch};

use crate::{Error, http::StatusCode};

/// A worker's best-effort background work, admitted until shutdown begins.
///
/// Finished tasks are reaped whenever new work is admitted, so the set holds
/// only work that may still be running. The same signal that closes
/// admission tells long-lived responses, such as event streams, to end.
pub(crate) struct Background {
    tasks: RefCell<JoinSet<()>>,
    stopping: watch::Sender<bool>,
}

impl Default for Background {
    fn default() -> Self {
        Self {
            tasks: RefCell::default(),
            stopping: watch::Sender::new(false),
        }
    }
}

impl Background {
    /// Spawns `future` on the current worker and tracks it.
    ///
    /// # Errors
    /// Returns a `503 Service Unavailable` once shutdown has begun.
    pub(crate) fn spawn(&self, future: impl Future<Output = ()> + 'static) -> Result<(), Error> {
        if *self.stopping.borrow() {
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
        self.stopping.send_replace(true);
        // Admission is closed, so the set can leave the cell while this waits.
        let mut tasks = self.tasks.replace(JoinSet::new());
        let settled = karmaio::time::timeout_at(deadline, async { while tasks.join_next().await.is_some() {} }).await;
        if settled.is_err() {
            tracing::warn!(
                target: "kavi::kernel",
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
        self.stopping.send_replace(true);
    }
}

/// Completes once the current worker starts stopping.
///
/// Outside a unit of work there is no worker to watch, so it never completes.
pub(crate) fn stopping() -> impl Future<Output = ()> + 'static {
    let receiver = crate::context::installed().map(|context| context.app().background.stopping.subscribe());
    async move {
        match receiver {
            Some(mut receiver) => {
                let _ = receiver.wait_for(|stopping| *stopping).await;
            }
            None => std::future::pending().await,
        }
    }
}
