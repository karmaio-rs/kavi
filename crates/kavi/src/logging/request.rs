//! The request's span and its summary line.

use std::{rc::Rc, time::Instant};

use super::REQUEST_TARGET;
use crate::{
    context::{self, Context},
    http::Method,
};

/// Creates the request's span, named as OpenTelemetry names server spans.
///
/// Channels never enable it, so it stays disabled, and costs nothing, until a
/// layer that exports spans asks for it.
pub(crate) fn span(method: &Method, path: &str, scheme: Option<&str>) -> tracing::Span {
    let method = otel_method(method);
    tracing::info_span!(
        target: REQUEST_TARGET,
        "request",
        otel.name = method.name,
        otel.kind = "server",
        otel.status_code = tracing::field::Empty,
        http.request.method = method.attribute,
        http.request.method_original = method.original,
        http.route = tracing::field::Empty,
        http.response.status_code = tracing::field::Empty,
        url.path = path,
        url.scheme = scheme,
    )
}

/// Records the route the request matched, which also names the span, as `GET /users/{user}`.
pub(crate) fn record_route(span: &tracing::Span, method: &Method, route: &str) {
    span.record("http.route", route);
    span.record("otel.name", format!("{} {route}", otel_method(method).name));
}

/// An HTTP method as OpenTelemetry's semantic conventions record it.
struct OtelMethod<'a> {
    /// `http.request.method`: the method, or `_OTHER` for a non-standard one.
    attribute: &'static str,
    /// `http.request.method_original`: a non-standard method as the request sent it.
    original: Option<&'a str>,
    /// The method in the span's name: the method, or `HTTP` for a non-standard one.
    name: &'static str,
}

fn otel_method(method: &Method) -> OtelMethod<'_> {
    let standard = match method.as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        "CONNECT" => "CONNECT",
        "TRACE" => "TRACE",
        other => {
            return OtelMethod {
                attribute: "_OTHER",
                original: Some(other),
                name: "HTTP",
            };
        }
    };
    OtelMethod {
        attribute: standard,
        original: None,
        name: standard,
    }
}

/// `499`, the status logged for a client that left before its response was sent.
const CLIENT_CLOSED_REQUEST: u16 = 499;

/// A request's summary line, written when the request ends, with its
/// `status`, `duration_ms`, and the response body `bytes` sent.
///
/// The line is written once the response's body has been sent, or when the
/// client disconnects first, which drops the dispatch or the body. Until the
/// body ends, the line records a client that left.
pub(crate) struct RequestLine {
    context: Rc<Context>,
    started: Instant,
    status: u16,
    /// The response body bytes sent so far.
    bytes: u64,
    /// Whether the line is logged at `debug` rather than `info`.
    quiet: bool,
}

impl RequestLine {
    /// Starts timing a request.
    pub(crate) fn start(context: &Rc<Context>, quiet: bool) -> Self {
        Self {
            context: Rc::clone(context),
            started: Instant::now(),
            status: CLIENT_CLOSED_REQUEST,
            bytes: 0,
            quiet,
        }
    }

    /// Records that the response, with `status`, was sent whole; the line is written when this drops.
    pub(crate) fn sent(&mut self, status: u16) {
        self.status = status;
    }

    /// Records how many response body bytes have been sent so far.
    pub(crate) fn set_bytes(&mut self, bytes: u64) {
        self.bytes = bytes;
    }

    /// Returns the request's span, when a layer enabled it.
    pub(crate) fn span(&self) -> Option<tracing::Span> {
        self.context.span().cloned()
    }
}

impl Drop for RequestLine {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        let status = self.status;
        let bytes = self.bytes;
        let duration_ms = (elapsed.as_secs_f64() * 1_000_000.0).round() / 1000.0;
        let span = self.context.span().filter(|span| !span.is_disabled());
        if let Some(span) = span {
            span.record("http.response.status_code", status);
            if status >= 500 {
                span.record("otel.status_code", "error");
            }
        }
        let _entered = span.map(tracing::Span::enter);
        context::sync(&self.context, || {
            let request = self.context.request();
            let method = request.map_or("", |request| request.method().as_str());
            let path = request.map_or("", |request| request.uri().path());
            if self.quiet {
                tracing::debug!(
                    target: REQUEST_TARGET,
                    status,
                    duration_ms,
                    bytes,
                    "{method} {path} {status} {}",
                    Elapsed(elapsed)
                );
            } else {
                tracing::info!(
                    target: REQUEST_TARGET,
                    status,
                    duration_ms,
                    bytes,
                    "{method} {path} {status} {}",
                    Elapsed(elapsed)
                );
            }
        });
    }
}

/// A duration as `0.42ms`, `12.3ms`, or `1.24s`.
struct Elapsed(std::time::Duration);

impl std::fmt::Display for Elapsed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let millis = self.0.as_secs_f64() * 1000.0;
        if millis < 10.0 {
            write!(formatter, "{millis:.2}ms")
        } else if millis < 1000.0 {
            write!(formatter, "{millis:.1}ms")
        } else {
            write!(formatter, "{:.2}s", millis / 1000.0)
        }
    }
}
