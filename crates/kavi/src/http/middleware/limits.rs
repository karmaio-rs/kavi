use std::{num::NonZeroUsize, rc::Rc};

use karmaio::sync::local::Semaphore;

use crate::{
    Error,
    dispatch::{Middleware, Next},
    http::{
        Request, Response, StatusCode,
        body::{BodyLimitExceeded, DEFAULT_BODY_LIMIT},
        header,
    },
    services::Dependencies,
};

/// Enforces a hard payload-byte ceiling, including for custom streaming consumers.
///
/// Known oversized bodies are rejected before dispatch, using the body's lower
/// size bound or a decimal Content-Length when Transfer-Encoding is absent.
/// Unknown-length bodies are checked as they are consumed, preserving streaming.
/// A read overflow returns a typed BodyLimitExceeded source to its consumer.
/// Controllers handle that failure and choose a response; middleware does not
/// override the response after downstream returns.
/// Controller work can begin before an unknown-length overflow is detected.
///
/// Configuration is captured when this middleware is registered. It is never
/// installed in request extensions. Parser and collection budgets are supplied
/// independently to extractors. Registrations tighten the same body ceiling and
/// count bytes already consumed without adding producer wrappers.
/// Unread bytes are not drained by this middleware; the server owns connection
/// reuse policy. Trailer bytes are covered by transport limits, not this counter.
/// A body forwarded as the response is checked when transmitted; a late failure
/// belongs to the connection and cannot replace already-sent response headers.
#[derive(Clone, Copy, Debug)]
pub struct BodyLimit(pub usize);

impl Default for BodyLimit {
    #[inline]
    fn default() -> Self {
        Self(DEFAULT_BODY_LIMIT)
    }
}

impl Middleware for BodyLimit {
    async fn handle(&self, request: &mut Request, next: Next<'_>, _: Dependencies<'_>) -> Result<Response, Error> {
        if declared_too_large(request, self.0) {
            return Err(Error::from(BodyLimitExceeded { limit: self.0 }));
        }
        if let Err(error) = request.body_mut().limit(self.0) {
            return Err(Error::from(error));
        }
        Ok(next.run(request).await)
    }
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

/// Bounds simultaneous dispatches on one worker.
///
/// By default overload is rejected with 503 and no requests are queued. Call
/// [`Self::queue_requests`] to wait for a permit in arrival order instead;
/// register [`super::RequestTimeout`] outside this middleware to bound that wait.
/// Clones share the same permits. The permit is released on success, failure,
/// unwinding, or cancellation of dispatch; a returned streaming response does
/// not retain it. Use server connection admission to bound ongoing network activity.
#[derive(Clone)]
pub struct ConcurrencyLimit {
    permits: Rc<Semaphore>,
    limit: usize,
    queue: bool,
}

impl ConcurrencyLimit {
    /// Creates a worker-local dispatch limit with no waiting queue.
    ///
    /// Limits above [`Semaphore::MAX_PERMITS`] are clamped to it.
    pub fn new(limit: NonZeroUsize) -> Self {
        let limit = limit.get().min(Semaphore::MAX_PERMITS);
        Self {
            permits: Rc::new(Semaphore::new(limit)),
            limit,
            queue: false,
        }
    }

    /// Waits for a free permit, first come first served, instead of returning 503.
    ///
    /// Waiting is unbounded unless an outer deadline cancels dispatch.
    pub fn queue_requests(mut self) -> Self {
        self.queue = true;
        self
    }

    /// Returns dispatches currently holding a permit.
    pub fn active(&self) -> usize {
        self.limit - self.permits.available_permits()
    }
}

impl Middleware for ConcurrencyLimit {
    async fn handle(&self, request: &mut Request, next: Next<'_>, _: Dependencies<'_>) -> Result<Response, Error> {
        // The semaphore is never closed, so acquisition fails only on overload.
        let permit = if self.queue {
            self.permits.acquire().await.ok()
        } else {
            self.permits.try_acquire().ok()
        };
        let Some(_permit) = permit else {
            return Err(Error::status(StatusCode::SERVICE_UNAVAILABLE));
        };
        Ok(next.run(request).await)
    }
}
