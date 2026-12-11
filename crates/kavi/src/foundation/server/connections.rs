use std::{future::Future, num::NonZeroUsize, time::Instant};

use karmaio::runtime::{Id, JoinError, JoinHandle, JoinSet, spawn_local};
use vakya::connection::{Connection, ConnectionOutcome, GracefulShutdown, Watcher};

use super::ConnectionError;

/// A completed connection, preserving its output and any task panic/cancellation.
#[must_use = "inspect connection errors and handle any upgraded transport"]
pub struct Completion<T> {
    /// The Karmaio task identity of the connection's driver.
    pub id: Id,
    /// The original driver result, or its task join failure.
    pub result: Result<T, JoinError>,
}

/// The listener runner's bounded set of local connection tasks.
///
/// Tasks live in a Karmaio [`JoinSet`], which wakes the runner only for the
/// task that finished. Each driver is watched by a Vakya [`GracefulShutdown`]
/// group, so shutdown asks connections to finish accepted work and escalates
/// to transport-settling abort at the deadline. Task abort is never
/// substituted for transport settlement.
pub(super) struct Connections<T> {
    tasks: JoinSet<T>,
    watcher: Watcher,
    // Taken when shutdown begins; `None` means admission has stopped.
    graceful: Option<GracefulShutdown>,
    shutdown: Option<JoinHandle<()>>,
    limit: NonZeroUsize,
}

impl<T: 'static> Connections<T> {
    pub(super) fn new(limit: NonZeroUsize) -> Self {
        let graceful = GracefulShutdown::new();
        Self {
            tasks: JoinSet::new(),
            watcher: graceful.watcher(),
            graceful: Some(graceful),
            shutdown: None,
            limit,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Returns whether admission is stopped or the connection cap is occupied.
    pub(super) fn is_full(&self) -> bool {
        self.graceful.is_none() || self.tasks.len() >= self.limit.get()
    }

    /// Registers a connection with the shutdown group and returns its driver.
    ///
    /// Registration happens here, before the driver is first polled.
    pub(super) fn watch<R, W, F>(&self, connection: Connection<F>) -> impl Future<Output = F::Output> + use<R, W, F, T>
    where
        F: Future<Output = Result<ConnectionOutcome<R, W>, ConnectionError>>,
    {
        self.watcher.clone().watch(connection)
    }

    /// Spawns one local driver. The caller checks capacity first.
    pub(super) fn spawn(&mut self, driver: impl Future<Output = T> + 'static) {
        debug_assert!(
            !self.is_full(),
            "admission is open and capacity was checked before accepting"
        );
        self.tasks.spawn(driver);
    }

    /// Awaits and reaps one result, or returns None for an empty set.
    ///
    /// Dropping this wait leaves all tasks in the set.
    pub(super) async fn next(&mut self) -> Option<Completion<T>> {
        self.tasks.join_next_with_id().await.map(|result| match result {
            Ok((id, output)) => Completion { id, result: Ok(output) },
            Err(error) => Completion {
                id: error.id(),
                result: Err(error),
            },
        })
    }

    /// Stops admission and requests graceful draining with an absolute deadline.
    ///
    /// Vakya escalates to cancellation at the deadline and settles retained I/O.
    /// Only the first request takes effect. Continue driving the set.
    pub(super) fn begin_shutdown(&mut self, deadline: Instant) {
        if let Some(graceful) = self.graceful.take() {
            self.shutdown = Some(spawn_local(graceful.shutdown_with_deadline(deadline)));
        }
    }

    /// Stops admission and requests immediate transport cancellation and settlement.
    pub(super) fn abort(&mut self) {
        self.begin_shutdown(Instant::now());
    }

    /// Awaits the shutdown request task once every connection has been reaped.
    pub(super) async fn settle(&mut self) {
        debug_assert!(self.is_empty(), "settle after reaping every connection");
        if let Some(shutdown) = self.shutdown.take() {
            // The group is empty, so the shutdown wait returns at once. It
            // cannot panic; a join error would only mean the runtime is stopping.
            let _ = shutdown.await;
        }
    }
}

impl<T> Drop for Connections<T> {
    // Dropping the runner forfeits awaited shutdown. Rather than drop drivers
    // mid-I/O, detach them and ask them to abort, which settles their transports.
    fn drop(&mut self) {
        self.tasks.detach_all();
        if let Some(graceful) = self.graceful.take() {
            drop(spawn_local(graceful.shutdown_with_deadline(Instant::now())));
        }
    }
}
