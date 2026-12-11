use crate::{
    Error,
    dispatch::Next,
    http::{Request, Response, cookies::Processor},
};

/// Emits queued response cookies for one scope.
///
/// The [`Processor`] comes from the application's services, so register one,
/// for example with `services.instance(Processor::from(config))`. The
/// application reports a missing processor when it is built. Register this
/// outside every component that queues cookies in the scope. Nested
/// registration emits once: the inner middleware consumes the queue, and the
/// outer one finds nothing left. An invalid generated header discards that
/// queue and fails with 500.
///
/// Handlers obtain a [`crate::http::cookies::CookieJar`] through
/// [`crate::http::RequestExt::cookies`].
#[crate::dispatch::middleware(crate = "crate")]
pub async fn cookies(processor: &Processor, request: &mut Request, next: Next<'_>) -> Result<Response, Error> {
    crate::http::cookies::mark_enabled(request);
    let mut response = next.run(request).await;
    crate::http::cookies::emit_cookies(&mut response, processor).map_err(Error::internal)?;
    Ok(response)
}
