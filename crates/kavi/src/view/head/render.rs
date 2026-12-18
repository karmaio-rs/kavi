//! Writes a resolved head as HTML.

use percent_encoding::percent_decode_str;

use super::element::Element;
use super::resolve::Resolved;
use super::schema::{SchemaEntry, SchemaProblem};
use crate::http::html::push_escaped;

/// The URLs that links resolve against when a head renders.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Urls<'a> {
    /// The request's origin, or `APP_URL` outside a request, such as
    /// `https://example.com`.
    pub(crate) origin: &'a str,
    /// The current page, or `None` outside a request.
    pub(crate) page: Option<Page<'a>>,
}

impl Urls<'_> {
    /// Resolves a path, such as `/hero.jpg`, against the origin. An absolute
    /// URL is returned as written.
    pub(crate) fn resolve(&self, href: &str) -> String {
        crate::routing::url::join_origin(self.origin, href)
    }
}

/// The current page's URL and query.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Page<'a> {
    /// The URL without its query.
    pub(crate) url: &'a str,
    /// The query, percent-encoded and without its `?`.
    pub(crate) query: &'a str,
}

impl Page<'_> {
    /// The URL with only the named query parameters, in the order named.
    /// Each kept pair stays encoded as the request sent it.
    pub(crate) fn url_keeping(&self, kept: &[String]) -> String {
        let pairs: Vec<(String, &str)> = self
            .query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let name = pair.split_once('=').map_or(pair, |(name, _)| name).replace('+', " ");
                (percent_decode_str(&name).decode_utf8_lossy().into_owned(), pair)
            })
            .collect();
        let mut query = Vec::new();
        for name in kept {
            query.extend(pairs.iter().filter(|(key, _)| key == name).map(|(_, pair)| *pair));
        }

        if query.is_empty() {
            self.url.to_owned()
        } else {
            format!("{}?{}", self.url, query.join("&"))
        }
    }
}

/// One rendered tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tag {
    Title(String),
    Meta {
        attribute: &'static str,
        name: String,
        content: String,
        media: Option<String>,
    },
    Link {
        rel: String,
        href: String,
        attributes: Vec<(String, Option<String>)>,
    },
    JsonLd(String),
}

impl Tag {
    pub(crate) fn meta(attribute: &'static str, name: &str, content: &str, media: Option<String>) -> Self {
        Self::Meta {
            attribute,
            name: name.to_owned(),
            content: content.to_owned(),
            media,
        }
    }

    pub(crate) fn link(rel: &str, href: &str, attributes: &[(String, Option<String>)]) -> Self {
        Self::Link {
            rel: rel.to_owned(),
            href: href.to_owned(),
            attributes: attributes.to_vec(),
        }
    }

    pub(crate) fn json_ld(json: &str) -> Self {
        Self::JsonLd(json.to_owned())
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Title(title) => {
                out.push_str("<title>");
                push_escaped(out, title);
                out.push_str("</title>");
            }
            Self::Meta {
                attribute: kind,
                name,
                content,
                media,
            } => {
                out.push_str("<meta");
                attribute(out, kind, name);
                attribute(out, "content", content);
                if let Some(media) = media {
                    attribute(out, "media", media);
                }
                out.push('>');
            }
            Self::Link { rel, href, attributes } => {
                out.push_str("<link");
                attribute(out, "rel", rel);
                attribute(out, "href", href);
                for (name, value) in attributes {
                    match value {
                        Some(value) => attribute(out, name, value),
                        None => {
                            out.push(' ');
                            out.push_str(name);
                        }
                    }
                }
                out.push('>');
            }
            Self::JsonLd(json) => {
                out.push_str(r#"<script type="application/ld+json">"#);
                escape_script(json, out);
                out.push_str("</script>");
            }
        }
    }
}

fn attribute(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    push_escaped(out, value);
    out.push('"');
}

/// Writes JSON with `<`, `>`, `&`, U+2028, and U+2029 as Unicode escapes, so
/// that a string such as `</script>` can't end the element. These characters
/// appear only inside JSON strings, where the escapes mean the same.
fn escape_script(json: &str, out: &mut String) {
    for character in json.chars() {
        match character {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            character => out.push(character),
        }
    }
}

/// Renders a resolved head's tags, one per line: the title, then each element
/// in family order, keeping insertion order within a family. Invalid schemas
/// render nothing and are returned as problems.
pub(crate) fn render(resolved: &Resolved, urls: &Urls<'_>) -> (String, Vec<SchemaProblem>) {
    let mut tags = Vec::new();
    if !resolved.title.is_empty() {
        tags.push(Tag::Title(resolved.title.clone()));
    }
    let mut problems = Vec::new();

    let mut elements: Vec<_> = resolved.elements.values().collect();
    elements.sort_by_key(|element| element.family());
    for element in elements {
        match element {
            Element::Schema(SchemaEntry::Invalid(problem)) => problems.push(problem.clone()),
            element => element.tags(urls, &mut tags),
        }
    }

    let mut html = String::new();
    for (index, tag) in tags.iter().enumerate() {
        if index > 0 {
            html.push('\n');
        }
        tag.write(&mut html);
    }
    (html, problems)
}
