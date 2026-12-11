//! Spawning worker-local tasks that keep the current context.
//!
//! [`spawn_local`] carries the spawner's [`crate::context::Context`] into the
//! new task, so slots, memoized values, scoped services, and the ambient
//! helpers keep working there. A task spawned with Karmaio's own
//! `karmaio::runtime::spawn_local` starts without a context.
//!
//! Ambient scopes owned by other crates, such as an ORM's connection scope,
//! are not carried yet.

use std::future::Future;

pub use karmaio::runtime::JoinHandle;

use crate::context;

/// Spawns a future on the current worker, carrying the current context into it.
///
/// The context is captured when this is called and stays alive until the task
/// ends, so the task may outlive the request that spawned it and still read
/// that request's context. Outside every unit of work the task runs without a
/// context, exactly as Karmaio's `spawn_local` would.
///
/// # Panics
/// Panics outside a Karmaio runtime.
pub fn spawn_local<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    match context::installed() {
        Some(context) => karmaio::runtime::spawn_local(async move { context::within(&context, future).await }),
        None => karmaio::runtime::spawn_local(future),
    }
}
