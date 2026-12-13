//! Conditional request evaluation shared by every validator-bearing response.
//!
//! [`Conditions`] captures a request's precondition fields once, and
//! [`Conditions::evaluate`] applies them to a representation's entity tag and
//! modification time in the order RFC 9110 §13.2.2 requires. File responses
//! and tagged responses use the same rules, so a client sees identical
//! `304 Not Modified` and `412 Precondition Failed` behavior from both.

use std::time::{SystemTime, UNIX_EPOCH};

use http::{
    HeaderValue, Method, StatusCode,
    header::{IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, IF_UNMODIFIED_SINCE},
};

use crate::http::Request;

/// A request's precondition fields, captured so the request can be released.
#[derive(Clone, Debug)]
pub(crate) struct Conditions {
    method: Method,
    if_match: Vec<HeaderValue>,
    if_unmodified_since: Option<HeaderValue>,
    if_none_match: Vec<HeaderValue>,
    if_modified_since: Option<HeaderValue>,
    if_range: Option<HeaderValue>,
}

impl Conditions {
    /// Captures the precondition fields of `request`.
    pub(crate) fn from_request(request: &Request) -> Self {
        let headers = request.headers();
        Self {
            method: request.method().clone(),
            if_match: headers.get_all(IF_MATCH).iter().cloned().collect(),
            if_unmodified_since: headers.get(IF_UNMODIFIED_SINCE).cloned(),
            if_none_match: headers.get_all(IF_NONE_MATCH).iter().cloned().collect(),
            if_modified_since: headers.get(IF_MODIFIED_SINCE).cloned(),
            if_range: headers.get(IF_RANGE).cloned(),
        }
    }

    /// Returns the request method the conditions were captured from.
    #[inline]
    pub(crate) fn method(&self) -> &Method {
        &self.method
    }

    /// Evaluates the preconditions against a representation's validators.
    ///
    /// Returns `412 Precondition Failed` when `If-Match` or
    /// `If-Unmodified-Since` fails, `304 Not Modified` when a `GET` or `HEAD`
    /// request's `If-None-Match` or `If-Modified-Since` shows the client's copy
    /// is current, `412` when `If-None-Match` matches another method, and
    /// `None` when the full response should be sent.
    pub(crate) fn evaluate(&self, etag: Option<&HeaderValue>, modified: Option<SystemTime>) -> Option<StatusCode> {
        if !self.if_match.is_empty() {
            if !if_match_matches(&self.if_match, etag) {
                return Some(StatusCode::PRECONDITION_FAILED);
            }
        } else if let Some(value) = &self.if_unmodified_since
            && let (Some(modified), Some(date)) = (modified.and_then(timestamp_second), parse_http_date(value))
            && modified > date
        {
            return Some(StatusCode::PRECONDITION_FAILED);
        }

        if !self.if_none_match.is_empty() {
            if if_none_match_matches(&self.if_none_match, etag) {
                return Some(if self.is_get_or_head() {
                    StatusCode::NOT_MODIFIED
                } else {
                    StatusCode::PRECONDITION_FAILED
                });
            }
        } else if self.is_get_or_head()
            && let Some(value) = &self.if_modified_since
            && let (Some(modified), Some(date)) = (modified.and_then(timestamp_second), parse_http_date(value))
            && modified <= date
        {
            return Some(StatusCode::NOT_MODIFIED);
        }

        None
    }

    /// Returns whether a `Range` request may be honored, per `If-Range`.
    ///
    /// Without `If-Range` the range applies. An entity tag must match strongly;
    /// a date must equal the modification time to the second.
    pub(crate) fn range_applies(&self, etag: Option<&HeaderValue>, modified: Option<SystemTime>) -> bool {
        let Some(value) = &self.if_range else {
            return true;
        };
        let Ok(text) = value.to_str() else {
            return false;
        };
        let text = text.trim();
        if text.starts_with('"') || text.starts_with("W/") {
            let Some(etag) = etag.and_then(|value| value.to_str().ok()).and_then(parse_etag) else {
                return false;
            };
            return parse_etag(text).is_some_and(|tag| !tag.weak && !etag.weak && tag.opaque == etag.opaque);
        }
        let Some(date) = parse_http_date(value) else {
            return false;
        };
        modified.and_then(timestamp_second) == Some(date)
    }

    fn is_get_or_head(&self) -> bool {
        self.method == Method::GET || self.method == Method::HEAD
    }
}

/// Returns whether `text` is exactly one valid entity tag, such as `"v1"` or `W/"v1"`.
pub(crate) fn is_entity_tag(text: &str) -> bool {
    parse_etag(text).is_some()
}

fn timestamp_second(time: SystemTime) -> Option<i64> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(seconds).ok()
}

fn parse_http_date(value: &HeaderValue) -> Option<i64> {
    let text = value.to_str().ok()?;
    let time = httpdate::parse_http_date(text).ok()?;
    timestamp_second(time)
}

fn if_match_matches(values: &[HeaderValue], etag: Option<&HeaderValue>) -> bool {
    match parse_etag_headers(values) {
        EtagCondition::Any => true,
        EtagCondition::Invalid => false,
        EtagCondition::List(tags) => {
            let Some(etag) = etag.and_then(|value| value.to_str().ok()).and_then(parse_etag) else {
                return false;
            };
            tags.iter()
                .any(|tag| !tag.weak && !etag.weak && tag.opaque == etag.opaque)
        }
    }
}

fn if_none_match_matches(values: &[HeaderValue], etag: Option<&HeaderValue>) -> bool {
    match parse_etag_headers(values) {
        EtagCondition::Any => true,
        EtagCondition::Invalid => false,
        EtagCondition::List(tags) => {
            let Some(etag) = etag.and_then(|value| value.to_str().ok()).and_then(parse_etag) else {
                return false;
            };
            tags.iter().any(|tag| tag.opaque == etag.opaque)
        }
    }
}

/// The combined value of an `If-Match` or `If-None-Match` field.
enum EtagCondition<'a> {
    Any,
    List(Vec<EntityTag<'a>>),
    Invalid,
}

fn parse_etag_headers(values: &[HeaderValue]) -> EtagCondition<'_> {
    if values.len() == 1 && values[0].to_str().ok().is_some_and(|text| text.trim() == "*") {
        return EtagCondition::Any;
    }
    let mut tags = Vec::new();
    for value in values {
        let Ok(text) = value.to_str() else {
            return EtagCondition::Invalid;
        };
        let Some(parsed) = parse_etag_list(text) else {
            return EtagCondition::Invalid;
        };
        tags.extend(parsed);
    }
    if tags.is_empty() {
        EtagCondition::Invalid
    } else {
        EtagCondition::List(tags)
    }
}

struct EntityTag<'a> {
    weak: bool,
    opaque: &'a str,
}

fn parse_etag_list(text: &str) -> Option<Vec<EntityTag<'_>>> {
    let mut tags = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (tag, next) = parse_etag_prefix(rest)?;
        tags.push(tag);
        rest = next.trim_start();
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(',')?;
    }
    (!tags.is_empty()).then_some(tags)
}

fn parse_etag(text: &str) -> Option<EntityTag<'_>> {
    let (tag, rest) = parse_etag_prefix(text.trim())?;
    rest.trim().is_empty().then_some(tag)
}

fn parse_etag_prefix(text: &str) -> Option<(EntityTag<'_>, &str)> {
    let (weak, rest) = match text.strip_prefix("W/") {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let opaque = &rest[..end];
    if opaque.chars().any(|c| c == '"' || c == '\u{7f}' || (c as u32) < 0x20) {
        return None;
    }
    Some((EntityTag { weak, opaque }, &rest[end + 1..]))
}
