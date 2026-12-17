//! Trusted HTML markup, sent as a response or placed in a view's data.

use std::fmt;

use serde::{Serialize, Serializer};

use super::{IntoResponse, Response, response::html_response};

/// HTML markup that is trusted as written: a rendered view, or markup built
/// with [`Html::raw`] or [`Html::escape`].
///
/// As a response it is `200 OK` with `text/html; charset=utf-8`. In a view's
/// data, a template displays it without escaping it again. Anywhere else it
/// serializes as a plain string.
///
/// ```rust
/// use kavi::http::{Html, IntoResponse, header};
///
/// let name = "<Taylor>";
/// let html = Html::raw(format!("<h1>Hello, {}</h1>", Html::escape(name)));
/// assert_eq!(html.as_str(), "<h1>Hello, &lt;Taylor&gt;</h1>");
///
/// let response = html.into_response();
/// assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html; charset=utf-8");
/// ```
///
/// To stream HTML as it is produced, send a [`Streamed`](super::Streamed)
/// body with a `text/html` content type instead.
#[must_use = "markup does nothing unless it's sent or displayed"]
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Html(String);

impl Html {
    /// Wraps markup to send or display as it is, without escaping it.
    ///
    /// Use it only for markup you trust. Untrusted markup can inject scripts
    /// into the page; escape text with [`Html::escape`] first.
    #[inline]
    pub fn raw(markup: impl Into<String>) -> Self {
        Self(markup.into())
    }

    /// Escapes text so that it displays as written: `&`, `<`, `>`, `"`, and
    /// `'` become character references.
    pub fn escape(text: impl AsRef<str>) -> Self {
        let text = text.as_ref();
        let mut escaped = String::with_capacity(text.len());
        push_escaped(&mut escaped, text);
        Self(escaped)
    }

    /// Returns the markup.
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the markup as a `String`.
    #[inline]
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }

    /// Returns whether the markup is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Appends `text` to `out` with HTML's special characters escaped.
///
/// Slashes are left alone, so URLs stay readable in the page's source.
pub(crate) fn push_escaped(out: &mut String, text: &str) {
    let mut last = 0;
    for (index, byte) in text.bytes().enumerate() {
        let entity = match byte {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&#x27;",
            _ => continue,
        };
        out.push_str(&text[last..index]);
        out.push_str(entity);
        last = index + 1;
    }
    out.push_str(&text[last..]);
}

impl fmt::Display for Html {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Html {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Html").field(&self.0).finish()
    }
}

impl From<Html> for String {
    #[inline]
    fn from(html: Html) -> Self {
        html.0
    }
}

/// Serializes as a plain string, except into a view's data, where the markup
/// stays trusted so the template doesn't escape it.
impl Serialize for Html {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[cfg(feature = "views")]
        if minijinja::value::serializing_for_value() {
            return minijinja::Value::from_safe_string(self.0.clone()).serialize(serializer);
        }
        serializer.serialize_str(&self.0)
    }
}

#[cfg(feature = "views")]
impl From<Html> for minijinja::Value {
    #[inline]
    fn from(html: Html) -> Self {
        Self::from_safe_string(html.0)
    }
}

impl IntoResponse for Html {
    #[inline]
    fn into_response(self) -> Response {
        html_response(self.0)
    }
}

/// Whether `name` can be written as an HTML attribute name without changing
/// the tag: not empty, and no whitespace, control characters, quotes, `<`,
/// `>`, `/`, or `=`.
#[cfg(feature = "views")]
pub(crate) fn is_attribute_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '/' | '='))
}
