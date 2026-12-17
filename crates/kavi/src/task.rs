//! Spawning worker-local tasks that keep the current context.
//!
//! [`background`] starts best-effort work that shouldn't delay a response,
//! reports its failures, and is waited for during graceful shutdown.
//! [`spawn_local`] is the plain primitive underneath: it carries the
//! spawner's [`crate::context::Context`] into the new task and returns a
//! handle, but nothing reports or awaits the task for you. In both, slots,
//! memoized values, scoped services, and the ambient helpers keep working. A
//! task spawned with Karmaio's own `karmaio::runtime::spawn_local` starts
//! without a context.
//!
//! Ambient scopes owned by other crates, such as an ORM's connection scope,
//! are not carried yet.

use std::future::Future;

pub use karmaio::runtime::JoinHandle;

use crate::{Error, context, error::PanicError, foundation::catch_panic};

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

/// Starts best-effort work on the current worker and reports its failures.
///
/// The work starts right away, carrying the current context. `Ok` means the
/// work started, not that it finished. A returned [`Error`] or a panic goes to
/// the application's [`crate::error::ErrorHandler`] as a report.
///
/// During graceful shutdown, each worker waits for work that has started,
/// until `APP_SHUTDOWN_TIMEOUT` runs out, before its services shut down, and
/// cancels what is still running then. The work isn't durable: nothing retries
/// it, and nothing runs it after the process exits.
///
/// ```rust,no_run
/// use kavi::{Error, dispatch::controller, http::Request};
///
/// async fn send_welcome_email() -> Result<(), Error> { Ok(()) }
///
/// #[controller]
/// async fn register(_request: &mut Request) -> Result<&'static str, Error> {
///     kavi::task::background(send_welcome_email())?;
///     Ok("Welcome aboard")
/// }
/// ```
///
/// # Errors
/// Fails outside every unit of work, and with `503 Service Unavailable` once
/// the worker has begun to shut down.
pub fn background<F>(future: F) -> Result<(), Error>
where
    F: Future<Output = Result<(), Error>> + 'static,
{
    let context = context::current()?;
    let work = {
        let context = std::rc::Rc::clone(&context);
        async move {
            context::within(&context, async {
                match catch_panic(future).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => crate::report(error),
                    Err(payload) => crate::report(Error::internal(PanicError::from_payload(&*payload))),
                }
            })
            .await;
        }
    };
    context.app().background.spawn(work)
}
