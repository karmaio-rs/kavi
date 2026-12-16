use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    Error,
    dispatch::Next,
    http::{HeaderValue, Request, Response},
};

/// Whether [`request_id`] accepts an incoming ID.
#[derive(Clone, Copy, Debug, Default)]
pub struct RequestIdOptions {
    trust_incoming: bool,
}

impl RequestIdOptions {
    /// Selects whether one nonempty textual incoming ID of at most 128 bytes is accepted.
    #[must_use]
    pub fn trust_incoming(mut self, enabled: bool) -> Self {
        self.trust_incoming = enabled;
        self
    }
}

/// Establishes an X-Request-Id and propagates it onto the downstream response.
///
/// [`RequestExt::id`](crate::http::RequestExt::id) returns the chosen ID, and
/// every log line the request writes carries it.
/// Incoming IDs are replaced by default. Generated IDs combine process, time,
/// and counter values; they are correlation labels, not security tokens. The
/// chosen ID is kept locally across the downstream await. Register it on the
/// application stack to cover routing errors and early framework rejections.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn request_id(request: &mut Request, next: Next<'_>, options: &RequestIdOptions) -> Result<Response, Error> {
    let mut values = request.headers().get_all("x-request-id").iter();
    let valid = options.trust_incoming
        && values
            .next()
            .is_some_and(|value| !value.is_empty() && value.as_bytes().len() <= 128 && value.to_str().is_ok())
        && values.next().is_none();
    if !valid {
        request.headers_mut().insert("x-request-id", generate_id());
    }
    let id = request.headers()["x-request-id"].clone();
    if let (Some(context), Ok(text)) = (crate::context::installed(), id.to_str()) {
        context.set_request_id(text);
    }
    request
        .extensions_mut()
        .insert(crate::http::request::RequestId(id.clone()));
    let mut response = next.run(request).await;
    response.headers_mut().entry("x-request-id").or_insert(id);
    Ok(response)
}

fn generate_id() -> HeaderValue {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let id = format!(
        "{:x}-{time:x}-{:x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    HeaderValue::try_from(id).expect("hexadecimal request ID")
}
