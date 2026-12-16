use std::{pin::pin, time::Instant};

use jiff::SignedDuration;
use karmaio::runtime::{CancellationSource, FutureExt};

use crate::{
    Error,
    dispatch::Next,
    http::{Request, Response, StatusCode, body::IncomingAbort},
};

/// The request deadline expired and downstream dispatch finished cleanup.
#[derive(Debug, thiserror::Error)]
#[error("request dispatch deadline expired")]
pub struct RequestTimedOut;

/// Cancels downstream operations, awaits cleanup, then fails with 504.
///
/// The timer covers dispatch and downstream middleware cleanup, not transmission
/// of the returned body. Direct Karmaio I/O inherits a local cancellation scope.
/// At the deadline, existing operations are cancelled, then downstream is polled
/// outside this scope so cleanup can perform new I/O. Outer scopes still apply.
/// The server also supplies a dedicated incoming-body cancellation capability on
/// the request, allowing passive upload waits to finish through body wrappers.
/// Neither a task nor its cleanup is detached.
///
/// Cancellation is cooperative. Noncooperative futures and separately spawned
/// tasks can delay completion indefinitely. Alternative body sources must arrange
/// their own cancellation cooperation. Successful response bodies retain the
/// scope owner for previously submitted I/O, without applying it to later reads
/// or extending the timer to transmission. Connection abort can drop dispatch
/// before cleanup completes.
///
/// The timeout is exclusive: the one closest to the route wins, so a route can
/// extend the application's. A downstream failure keeps its own error. A
/// negative timeout expires at once.
#[crate::dispatch::middleware(exclusive, crate = "crate")]
pub async fn request_timeout(
    request: &mut Request,
    next: Next<'_>,
    timeout: &SignedDuration,
) -> Result<Response, Error> {
    let Some(deadline) = Instant::now().checked_add(crate::support::duration::to_std(*timeout)) else {
        return Err(Error::internal(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unrepresentable request timeout",
        )));
    };
    let incoming = request.extensions().get::<IncomingAbort>().cloned();
    let source = CancellationSource::new();
    let mut call = pin!(next.try_run(request));
    // The scoped wrapper borrows `call`, so the timeout drops only the
    // wrapper; `call` stays pinned here and is awaited for cleanup below.
    match karmaio::time::timeout_at(deadline, call.as_mut().with_cancellation(source.token())).await {
        Ok(Ok(mut response)) => {
            response.body_mut().retain_dispatch_scope(source);
            Ok(response)
        }
        Ok(Err(error)) => Err(error),
        Err(_elapsed) => {
            source.cancel();
            if let Some(incoming) = incoming {
                incoming.cancel();
            }
            let _ = call.await;
            Err(Error::with_status(StatusCode::GATEWAY_TIMEOUT, RequestTimedOut))
        }
    }
}
