//! `Accept` header parsing and media-type matching for content negotiation.
//!
//! Media ranges are ordered by quality value, then by specificity as RFC 9110
//! §12.5.1 describes (`text/html` before `text/*` before `*/*`), then by
//! their order in the request. Ranges with `q=0` are left out. Types compare
//! case-insensitively without allocating.

use std::borrow::Cow;

use http::{HeaderMap, header::ACCEPT};

/// One media range from an `Accept` header.
struct Range<'a> {
    kind: &'a str,
    quality: f32,
    specificity: u8,
}

/// Returns the acceptable media ranges, the most preferred first.
pub(super) fn acceptable_types(headers: &HeaderMap) -> Vec<&str> {
    let mut ranges: Vec<Range<'_>> = headers
        .get_all(ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(parse_range)
        .collect();
    // A stable sort keeps the request's order among equals.
    ranges.sort_by(|a, b| b.quality.total_cmp(&a.quality).then(b.specificity.cmp(&a.specificity)));
    ranges.into_iter().map(|range| range.kind).collect()
}

fn parse_range(item: &str) -> Option<Range<'_>> {
    let mut parts = item.split(';');
    let kind = parts.next()?.trim();
    if kind.is_empty() {
        return None;
    }
    let mut quality = 1.0;
    let mut parameters = 0u8;
    for parameter in parts {
        let Some((name, value)) = parameter.trim().split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("q") {
            quality = value.trim().parse::<f32>().ok().filter(|q| (0.0..=1.0).contains(q))?;
        } else {
            parameters = parameters.saturating_add(1);
        }
    }
    let specificity = match kind.split_once('/') {
        Some(("*", "*")) => 0,
        Some((_, "*")) => 1,
        _ if kind == "*" => 0,
        _ => 2u8.saturating_add(parameters),
    };
    (quality > 0.0).then_some(Range {
        kind,
        quality,
        specificity,
    })
}

/// Expands a short name such as `"json"` or `"csv"` into a full media type.
pub(super) fn full_type(kind: &str) -> Cow<'_, str> {
    if kind.contains('/') {
        Cow::Borrowed(kind)
    } else {
        Cow::Borrowed(mime_guess::from_ext(kind).first_raw().unwrap_or(kind))
    }
}

/// Whether the range `accept` covers the type `kind`.
///
/// A wildcard subtype matches any subtype of its type, and a structured
/// suffix matches its base, so `json` covers `application/vnd.api+json`.
pub(super) fn matches(accept: &str, kind: &str) -> bool {
    if accept.eq_ignore_ascii_case(kind) {
        return true;
    }
    let (accept_type, accept_subtype) = accept.split_once('/').unwrap_or((accept, ""));
    let (kind_type, kind_subtype) = kind.split_once('/').unwrap_or((kind, ""));
    accept_type.eq_ignore_ascii_case(kind_type) && (accept_subtype == "*" || has_suffix(kind_subtype, accept_subtype))
}

/// Whether `subtype` ends with `+suffix`, ignoring case.
fn has_suffix(subtype: &str, suffix: &str) -> bool {
    let (subtype, suffix) = (subtype.as_bytes(), suffix.as_bytes());
    subtype.len() > suffix.len()
        && subtype[subtype.len() - suffix.len() - 1] == b'+'
        && subtype[subtype.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// Whether a range accepts anything.
pub(super) fn is_wildcard(accept: &str) -> bool {
    accept == "*/*" || accept == "*"
}

/// Whether a media type is JSON or a JSON-structured type.
pub(super) fn is_json(kind: &str) -> bool {
    let subtype = kind.split_once('/').map_or("", |(_, subtype)| subtype);
    subtype.eq_ignore_ascii_case("json") || has_suffix(subtype, "json")
}
