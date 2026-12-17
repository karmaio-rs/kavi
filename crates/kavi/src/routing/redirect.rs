//! Redirect routes: a route whose controller redirects to another URI, filled
//! with the request's parameters.

use std::fmt::Write;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use super::RouteParams;
use crate::{
    Error, context,
    dispatch::Controller,
    http::{IntoResponse, Redirect, Request, Response, ResponseExt, StatusCode},
    routing::Untyped,
    services::Dependencies,
};

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
const WILDCARD: &AsciiSet = &SEGMENT.remove(b'/');

/// A redirect destination with placeholders for the route's parameters.
#[derive(Debug)]
pub(super) struct Destination {
    pieces: Vec<Piece>,
}

#[derive(Debug)]
enum Piece {
    Literal(String),
    Parameter(Placeholder),
}

#[derive(Debug)]
struct Placeholder {
    name: String,
    /// `{*name}`: the value keeps its slashes.
    wildcard: bool,
    /// `{name?}`: the parameter may be left out.
    optional: bool,
    /// Whether the placeholder is a whole path segment, dropped with its slash
    /// when left out.
    segment: bool,
    /// Whether the placeholder is in the path, rather than the query or fragment.
    in_path: bool,
}

/// A route's parameter, for checking a destination against it.
pub(super) struct Parameter<'a> {
    pub(super) name: &'a str,
    pub(super) optional: bool,
}

impl Destination {
    /// Parses a destination such as `/posts/{post}` or `https://example.com/{*path}`.
    ///
    /// # Errors
    /// Returns why the destination is malformed.
    pub(super) fn parse(to: &str) -> Result<Self, String> {
        // In an absolute destination, the scheme and authority take no parameters.
        let start = match to.find("://") {
            Some(scheme) => {
                let authority = scheme + 3;
                let end = to[authority..]
                    .find(['/', '?', '#'])
                    .map_or(to.len(), |end| authority + end);
                if to[..end].contains(['{', '}']) {
                    return Err(
                        "only the path, query string, and fragment of an absolute destination take parameters"
                            .to_owned(),
                    );
                }
                end
            }
            None => 0,
        };
        let mut pieces = vec![Piece::Literal(to[..start].to_owned())];
        let mut literal = String::new();
        let mut in_path = true;
        let mut chars = to[start..].char_indices().peekable();
        while let Some((index, c)) = chars.next() {
            match c {
                '{' | '}' if chars.peek().map(|&(_, next)| next) == Some(c) => {
                    chars.next();
                    literal.push(c);
                }
                '}' => return Err("unmatched `}`; write `}}` for a literal brace".to_owned()),
                '{' => {
                    let body_start = start + index + 1;
                    let close = to[body_start..]
                        .find('}')
                        .ok_or_else(|| "unmatched `{`; write `{{` for a literal brace".to_owned())?;
                    let body = &to[body_start..body_start + close];
                    for _ in 0..=body.chars().count() {
                        chars.next();
                    }
                    let (body, optional) = body.strip_suffix('?').map_or((body, false), |body| (body, true));
                    let (name, wildcard) = body.strip_prefix('*').map_or((body, false), |name| (name, true));
                    if name.is_empty() || name.contains(['/', '*', ':', '?', '{']) {
                        return Err(format!("`{{{body}}}` isn't a parameter placeholder"));
                    }
                    let after = to[body_start + close + 1..].chars().next();
                    let segment = in_path && literal.ends_with('/') && matches!(after, None | Some('/' | '?' | '#'));
                    pieces.push(Piece::Literal(std::mem::take(&mut literal)));
                    pieces.push(Piece::Parameter(Placeholder {
                        name: name.to_owned(),
                        wildcard,
                        optional,
                        segment,
                        in_path,
                    }));
                }
                '?' | '#' => {
                    in_path = false;
                    literal.push(c);
                }
                c => literal.push(c),
            }
        }
        pieces.push(Piece::Literal(literal));
        pieces.retain(|piece| !matches!(piece, Piece::Literal(text) if text.is_empty()));
        Ok(Self { pieces })
    }

    /// Checks the destination's placeholders against the route's parameters.
    ///
    /// # Errors
    /// Returns why the destination doesn't fit the route: an unknown
    /// parameter, an optional parameter written without `?` or a required one
    /// with it, or path text after a segment that may be left out.
    pub(super) fn check(&self, parameters: &[Parameter<'_>]) -> Result<(), String> {
        let mut omissible: Option<&str> = None;
        for piece in &self.pieces {
            match piece {
                Piece::Parameter(placeholder) => {
                    let parameter = parameters
                        .iter()
                        .find(|parameter| parameter.name == placeholder.name)
                        .ok_or_else(|| format!("the route has no `{}` parameter", placeholder.name))?;
                    match (parameter.optional, placeholder.optional) {
                        (true, false) => {
                            return Err(format!(
                                "`{0}` is optional in the route, so write it as `{{{0}?}}`",
                                placeholder.name
                            ));
                        }
                        (false, true) => {
                            return Err(format!(
                                "`{0}` isn't optional in the route, so write it as `{{{0}}}`",
                                placeholder.name
                            ));
                        }
                        _ => {}
                    }
                    if placeholder.in_path {
                        if let Some(prior) = omissible
                            && !placeholder.optional
                        {
                            return Err(format!(
                                "`{}` comes after `{prior}`, which may be left out",
                                placeholder.name
                            ));
                        }
                        if placeholder.optional && placeholder.segment {
                            omissible.get_or_insert(&placeholder.name);
                        }
                    }
                }
                Piece::Literal(text) => {
                    let path_text = text.split(['?', '#']).next().unwrap_or_default();
                    if let Some(prior) = omissible
                        && path_text.chars().any(|c| c != '/')
                    {
                        return Err(format!("path text comes after `{prior}`, which may be left out"));
                    }
                    if path_text.len() != text.len() {
                        omissible = None;
                    }
                }
            }
        }
        Ok(())
    }

    /// Fills the destination with the request's parameters.
    fn fill(&self, params: RouteParams<'_>) -> String {
        let mut location = String::new();
        for piece in &self.pieces {
            match piece {
                Piece::Literal(text) => location.push_str(text),
                Piece::Parameter(placeholder) => {
                    let value = params
                        .clone()
                        .find_map(|(name, value)| (name == placeholder.name).then_some(value))
                        .filter(|value| !value.is_empty());
                    let Some(value) = value else {
                        if placeholder.segment {
                            location.pop();
                        }
                        continue;
                    };
                    let set = match (placeholder.in_path, placeholder.wildcard) {
                        (true, true) => WILDCARD,
                        _ => SEGMENT,
                    };
                    write!(location, "{}", utf8_percent_encode(value, set)).expect("writing to a String");
                }
            }
        }
        if location.is_empty() {
            location.push('/');
        }
        location
    }
}

/// The controller of a redirect route.
pub(super) struct RedirectTo {
    /// The parsed destination; a malformed one fails the build, so it never runs.
    destination: Result<Destination, String>,
    status: StatusCode,
}

impl RedirectTo {
    pub(super) fn new(to: &str, status: StatusCode) -> Self {
        Self {
            destination: Destination::parse(to),
            status,
        }
    }
}

impl Controller for RedirectTo {
    type Params = Untyped;

    #[inline]
    fn name(&self) -> &'static str {
        "redirect"
    }

    async fn handle(&self, _: &mut Request, _: Dependencies<'_>) -> Result<Response, Error> {
        let destination = self
            .destination
            .as_ref()
            .map_err(|reason| Error::internal(InvalidDestination(reason.clone())))?;
        let context = context::current()?;
        let params = context.route().map(|route| route.params()).unwrap_or_default();
        Redirect::to(destination.fill(params))
            .with_status(self.status)
            .into_outcome()
    }
}

/// A redirect destination that didn't parse.
#[derive(Debug, thiserror::Error)]
#[error("invalid redirect destination: {0}")]
struct InvalidDestination(String);

/// Renders a view for a route without a controller of its own.
#[cfg(feature = "views")]
pub(super) struct ViewRoute {
    name: String,
}

#[cfg(feature = "views")]
impl ViewRoute {
    pub(super) fn new(name: &str) -> Self {
        Self { name: name.to_owned() }
    }
}

#[cfg(feature = "views")]
impl Controller for ViewRoute {
    type Params = Untyped;

    #[inline]
    fn name(&self) -> &'static str {
        "view"
    }

    async fn handle(&self, _: &mut Request, _: Dependencies<'_>) -> Result<Response, Error> {
        crate::view::view(self.name.as_str(), ()).into_outcome()
    }
}
