use super::HeaderMap;

// Preserve the existing first-value and invalid-UTF-8 behavior of body extractors.
pub(super) fn value(headers: &HeaderMap) -> &str {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

pub(super) fn parse(headers: &HeaderMap) -> Option<mime::Mime> {
    value(headers).parse().ok()
}
