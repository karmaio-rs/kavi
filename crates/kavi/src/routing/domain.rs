use std::borrow::Cow;

use regex::Regex;

use super::{
    PatternError, UrlError,
    params::{Captures, Param},
    pattern::{Capture, apply_constraint},
};

/// A host pattern for a group of routes, such as `{account}.example.com`.
///
/// A domain is a host name without a scheme or port. Each label is either
/// literal text, matched without regard to letter case, or a whole capture,
/// such as `{account}`, which matches exactly one nonempty label. A capture
/// may name a model field, as `{team:slug}` does, but cannot be optional or a
/// catch-all. Captured values are lowercase.
#[derive(Clone, Debug)]
pub struct Domain {
    text: String,
    labels: Vec<Label>,
    pub(super) captures: Vec<Capture>,
}

#[derive(Clone, Debug)]
enum Label {
    Literal(String),
    Capture(usize),
}

impl Domain {
    /// Parses a domain pattern.
    ///
    /// # Errors
    /// Returns an error for an empty label, a label mixing text and a capture,
    /// characters a host name cannot contain, a port or scheme, and optional,
    /// catch-all, malformed, or duplicate captures.
    pub(super) fn parse(text: &str) -> Result<Self, PatternError> {
        let invalid = |reason| PatternError::InvalidDomain {
            domain: text.to_owned(),
            reason,
        };
        let trimmed = text.strip_suffix('.').unwrap_or(text);
        if trimmed.is_empty() {
            return Err(invalid("a domain has at least one label"));
        }
        let mut domain = Self {
            text: String::with_capacity(trimmed.len()),
            labels: Vec::new(),
            captures: Vec::new(),
        };
        for label in trimmed.split('.') {
            if !domain.text.is_empty() {
                domain.text.push('.');
            }
            if let Some(body) = label.strip_prefix('{') {
                let body = body
                    .strip_suffix('}')
                    .filter(|body| !body.contains(['{', '}']))
                    .ok_or_else(|| invalid("a capture is a whole label, as in `{account}.example.com`"))?;
                let capture = Capture::parse(body)?;
                if capture.optional || capture.catch_all {
                    return Err(invalid("a domain capture can't be optional or a catch-all"));
                }
                if domain.captures.iter().any(|prior| prior.name == capture.name) {
                    return Err(PatternError::DuplicateCapture { name: capture.name });
                }
                domain.text.push_str(label);
                domain.labels.push(Label::Capture(domain.captures.len()));
                domain.captures.push(capture);
            } else {
                let valid = !label.is_empty()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
                if !valid {
                    return Err(invalid(
                        "labels are nonempty and contain only letters, digits, `-`, and `_`; leave out the scheme and port",
                    ));
                }
                let literal = label.to_ascii_lowercase();
                domain.text.push_str(&literal);
                domain.labels.push(Label::Literal(literal));
            }
        }
        Ok(domain)
    }

    /// Returns the canonical pattern, with literal labels in lowercase.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns the capture names in declaration order.
    pub fn capture_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.captures.iter().map(|capture| capture.name.as_str())
    }

    pub(super) fn apply_constraint(&mut self, name: &str, expression: &str, regex: Regex) -> Result<(), PatternError> {
        apply_constraint(&mut self.captures, name, expression, regex)
    }

    /// Matches a request's host, without its port, and appends its captures.
    ///
    /// Returns whether the host matches. Captures are allocated only for a
    /// host that matches; `params` is left as it was otherwise.
    pub(super) fn matches(&self, host: &str, params: &mut Captures) -> bool {
        let host = host.strip_suffix('.').unwrap_or(host);
        let matches = host.split('.').count() == self.labels.len()
            && self.labels(host).all(|(label, value)| match label {
                Label::Literal(literal) => literal.eq_ignore_ascii_case(value),
                Label::Capture(slot) => !value.is_empty() && self.captures[*slot].matches(&lowercase(value)),
            });
        if !matches {
            return false;
        }
        for (label, value) in self.labels(host) {
            if let Label::Capture(_) = label {
                params.push(Param::Decoded(value.to_ascii_lowercase().into_boxed_str()));
            }
        }
        true
    }

    /// Pairs the pattern's labels with the host's.
    fn labels<'a>(&'a self, host: &'a str) -> impl Iterator<Item = (&'a Label, &'a str)> {
        self.labels.iter().zip(host.split('.'))
    }

    /// Fills the domain's captures, for a URL to one of its routes.
    ///
    /// # Errors
    /// Returns an error for a missing, empty, or constraint-invalid value, or a
    /// value that isn't a single host label.
    pub(super) fn fill<'v>(&self, mut value: impl FnMut(&Capture) -> Option<&'v str>) -> Result<String, UrlError> {
        let mut host = String::with_capacity(self.text.len());
        for label in &self.labels {
            if !host.is_empty() {
                host.push('.');
            }
            match label {
                Label::Literal(literal) => host.push_str(literal),
                Label::Capture(slot) => {
                    let capture = &self.captures[*slot];
                    let given = value(capture).ok_or_else(|| UrlError::MissingParameter {
                        name: capture.name.clone(),
                    })?;
                    capture.validate(given)?;
                    let label_like = given
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
                    if !label_like {
                        return Err(UrlError::InvalidHostLabel {
                            name: capture.name.clone(),
                            value: given.to_owned(),
                        });
                    }
                    host.push_str(&given.to_ascii_lowercase());
                }
            }
        }
        Ok(host)
    }
}

/// A host label in lowercase, borrowed when it already is.
fn lowercase(label: &str) -> Cow<'_, str> {
    if label.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(label.to_ascii_lowercase())
    } else {
        Cow::Borrowed(label)
    }
}
