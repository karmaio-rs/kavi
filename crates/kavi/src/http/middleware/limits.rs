use std::{num::NonZeroUsize, rc::Rc};

use karmaio::sync::local::Semaphore;

use crate::{
    Error,
    dispatch::Next,
    http::{Request, Response, StatusCode, body::BodyLimitExceeded, header},
};

/// Enforces a hard payload-byte ceiling, including for custom streaming consumers.
///
/// Known oversized bodies are rejected before dispatch, using the body's lower
/// size bound or a decimal Content-Length when Transfer-Encoding is absent.
/// Unknown-length bodies are checked as they are consumed, preserving streaming.
/// A read overflow returns a typed BodyLimitExceeded source to its consumer,
/// which handles that failure and chooses a response. Controller work can
/// begin before an unknown-length overflow is detected.
///
/// The limit is exclusive: the one closest to the route wins, so a route can
/// raise or lower the application's. Reading input loads the body under this
/// ceiling, 2 MiB without one; a body loaded earlier, as
/// [`method_override`](super::method_override) may do before routing, is
/// checked against it again. The `input` config section separately limits a
/// form's fields and files. Unread bytes are not drained; the
/// server owns connection reuse policy. Trailer bytes are covered by transport
/// limits, not this counter. A body forwarded as the response is checked when
/// transmitted, where a late failure belongs to the connection. The default
/// stack uses [`crate::http::body::DEFAULT_BODY_LIMIT`].
#[crate::dispatch::middleware(exclusive, crate = "crate")]
pub async fn body_limit(request: &mut Request, next: Next<'_>, limit: &usize) -> Result<Response, Error> {
    let limit = *limit;
    if declared_too_large(request, limit) {
        return Err(BodyLimitExceeded { limit }.into());
    }
    request.body_mut().limit(limit)?;
    Ok(next.run(request).await)
}

fn declared_too_large(request: &Request, limit: usize) -> bool {
    if request.headers().contains_key(header::TRANSFER_ENCODING) {
        return false;
    }
    // Protocol framing validation belongs to the server. A usable decimal length
    // also allows early rejection of synthetic bodies without useful size hints.
    request.headers().get_all(header::CONTENT_LENGTH).iter().any(|value| {
        let bytes = value.as_bytes();
        !bytes.is_empty()
            && bytes.iter().all(u8::is_ascii_digit)
            && value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .is_none_or(|length| length > limit as u64)
    })
}

/// How many dispatches [`concurrency_limit`] admits at once on a worker.
///
/// Its permits live in the registered middleware, so each worker counts its
/// own dispatches.
pub struct ConcurrencyOptions {
    permits: Rc<Semaphore>,
    queue: bool,
}

impl ConcurrencyOptions {
    /// Admits at most `limit` dispatches at once, rejecting the rest with 503.
    ///
    /// Limits above [`Semaphore::MAX_PERMITS`] are clamped to it.
    pub fn new(limit: NonZeroUsize) -> Self {
        Self {
            permits: Rc::new(Semaphore::new(limit.get().min(Semaphore::MAX_PERMITS))),
            queue: false,
        }
    }

    /// Waits for a free permit, first come first served, instead of returning 503.
    ///
    /// Waiting is unbounded unless an outer deadline cancels dispatch.
    #[must_use]
    pub fn queue(mut self) -> Self {
        self.queue = true;
        self
    }
}

/// Bounds simultaneous dispatches on one worker.
///
/// By default overload is rejected with 503 and no requests are queued; see
/// [`ConcurrencyOptions::queue`]. Register `request_timeout` outside this
/// middleware to bound a queued wait. The permit is released on success,
/// failure, unwinding, or cancellation of dispatch; a returned streaming
/// response does not retain it. Use server connection admission to bound
/// ongoing network activity.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn concurrency_limit(
    request: &mut Request,
    next: Next<'_>,
    options: &ConcurrencyOptions,
) -> Result<Response, Error> {
    // The semaphore is never closed, so acquisition fails only on overload.
    let permit = if options.queue {
        options.permits.acquire().await.ok()
    } else {
        options.permits.try_acquire().ok()
    };
    let Some(_permit) = permit else {
        return Err(Error::status(StatusCode::SERVICE_UNAVAILABLE));
    };
    Ok(next.run(request).await)
}
