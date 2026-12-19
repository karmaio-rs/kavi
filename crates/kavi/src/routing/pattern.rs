use std::{collections::HashSet, fmt::Write};

use percent_encoding::{AsciiSet, CONTROLS, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use regex_syntax::hir::{Hir, Look};

use super::UrlError;
use crate::http::Uri;

const LITERAL: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'\\')
    .add(b'%');
const PARAMETER: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
const CATCH_ALL: &AsciiSet = &PARAMETER.remove(b'/');

/// Invalid route syntax or a constraint that cannot be attached to a capture.
#[derive(Debug, thiserror::Error)]
pub enum PatternError {
    /// Declarations must be absolute paths without a query or fragment.
    #[error("a route declaration must start with '/' and exclude query and fragment")]
    InvalidPath,
    /// Braces do not delimit a well-formed capture.
    #[error("malformed capture or unmatched brace; write `{{{{` or `}}}}` for a literal brace")]
    InvalidCapture,
    /// A capture name is empty or contains a reserved character.
    #[error("invalid capture name {name:?}: names are nonempty and exclude '/', '*', ':', '?', and braces")]
    InvalidName {
        /// The capture's name.
        name: String,
    },
    /// A capture's model field is not an identifier.
    #[error("invalid field {field:?} in capture {name:?}: name the field to find the model by, as in `{{post:slug}}`")]
    InvalidField {
        /// The capture's name.
        name: String,
        /// The field as written.
        field: String,
    },
    /// A catch-all capture names a model field.
    #[error("catch-all capture {name:?} cannot name a field")]
    CatchAllField {
        /// The capture's name.
        name: String,
    },
    /// A catch-all capture is marked optional.
    #[error("catch-all capture {name:?} cannot be optional")]
    OptionalCatchAll {
        /// The capture's name.
        name: String,
    },
    /// A capture name occurs more than once, including across groups.
    #[error("duplicate capture {name:?}")]
    DuplicateCapture {
        /// The capture's name.
        name: String,
    },
    /// Only one capture is allowed within a path segment.
    #[error("only one capture is allowed per path segment")]
    MultipleCaptures,
    /// A catch-all must consume the final part of the path.
    #[error("a catch-all must be the final part of the path")]
    NonterminalCatchAll,
    /// A domain is not a host name whose labels are literals or whole captures.
    #[error("invalid domain {domain:?}: {reason}")]
    InvalidDomain {
        /// The domain as written.
        domain: String,
        /// Why the domain is invalid.
        reason: &'static str,
    },
    /// An optional capture is not a whole segment at the end of the path.
    #[error("optional capture {name:?} must be a whole segment, followed only by other optional segments")]
    NonterminalOptional {
        /// The capture's name.
        name: String,
    },
    /// A constraint references no capture in the pattern.
    #[error("unknown capture {name:?}")]
    UnknownCapture {
        /// The capture's name.
        name: String,
    },
    /// A full-value Rust regex could not be compiled.
    #[error("invalid constraint for {name:?}: {source}")]
    InvalidConstraint {
        /// The capture's name.
        name: String,
        /// Why the regex doesn't compile.
        #[source]
        source: regex::Error,
    },
}

/// A route's compiled path pattern, as the route catalog describes it.
///
/// Supports `/users/{id}`, `/images/{file}.png`, `/files/{*rest}`, trailing
/// optional segments such as `/archive/{year?}/{month?}`, and model fields such
/// as `/posts/{post:slug}`. A capture's name is still `post`; the field tells
/// route-model binding which column to look the model up by.
///
/// Escape literal braces with `{{` and `}}`. Unicode literals are encoded;
/// existing valid percent escapes are preserved, including their case.
/// Trailing slashes are not significant: `/users/` declares `/users`, and
/// requests are recognized with their trailing slashes removed.
#[derive(Clone, Debug)]
pub struct Pattern {
    text: String,
    parts: Vec<Part>,
    pub(super) captures: Vec<Capture>,
}

#[derive(Clone, Debug)]
enum Part {
    Literal(String),
    Capture(usize),
}

#[derive(Clone, Debug)]
pub(super) struct Capture {
    pub(super) name: String,
    pub(super) catch_all: bool,
    pub(super) optional: bool,
    pub(super) field: Option<String>,
    constraint: Option<Regex>,
    expression: Option<String>,
}

/// Structural tokens contain no capture names or constraints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Token {
    Byte(u8),
    Parameter,
    CatchAll,
}

impl Token {
    #[inline]
    pub(super) fn is_capture(self) -> bool {
        !matches!(self, Self::Byte(_))
    }
}

/// One path the matcher recognizes for a pattern: all of it, or the pattern
/// without some of its trailing optional segments.
pub(super) struct Variant {
    pub(super) tokens: Vec<Token>,
    /// How many of the pattern's captures this variant binds.
    pub(super) arity: usize,
}

impl Pattern {
    /// Parses and encodes a declaration independently of any routing table.
    ///
    /// # Errors
    /// Returns an error for invalid paths, malformed, misnamed, or duplicate
    /// captures, multiple captures in one segment, nonterminal catch-alls, and
    /// optional captures that are not trailing whole segments.
    pub(super) fn parse(declaration: &str) -> Result<Self, PatternError> {
        if !declaration.starts_with('/') || !markers_inside_captures(declaration) {
            return Err(PatternError::InvalidPath);
        }
        let mut raw = declaration.chars().peekable();
        let mut chars = std::iter::from_fn(|| {
            let c = raw.next()?;
            let escaped = matches!(c, '{' | '}') && raw.peek() == Some(&c);
            if escaped {
                raw.next();
            }
            Some((c, escaped))
        })
        .peekable();

        let mut pattern = Self {
            text: String::new(),
            parts: Vec::new(),
            captures: Vec::new(),
        };
        let mut names = HashSet::new();
        let mut literal = String::new();
        let mut captured = false;
        while let Some((c, escaped)) = chars.next() {
            if c == '}' && !escaped {
                return Err(PatternError::InvalidCapture);
            }
            if c != '{' || escaped {
                if c == '/' {
                    captured = false;
                }
                literal.push(c);
                continue;
            }
            if captured {
                return Err(PatternError::MultipleCaptures);
            }
            captured = true;
            pattern.push_literal(&std::mem::take(&mut literal));

            let mut body = String::new();
            loop {
                match chars.next() {
                    Some(('}', false)) => break,
                    Some(('{' | '}', _)) | None => return Err(PatternError::InvalidCapture),
                    Some((c, _)) => body.push(c),
                }
            }
            let capture = Capture::parse(&body)?;
            if capture.catch_all && chars.peek().is_some() {
                return Err(PatternError::NonterminalCatchAll);
            }
            if !names.insert(capture.name.clone()) {
                return Err(PatternError::DuplicateCapture { name: capture.name });
            }
            pattern.parts.push(Part::Capture(pattern.captures.len()));
            pattern.captures.push(capture);
        }
        pattern.push_literal(&literal);
        pattern.trim_trailing_slashes();
        pattern.validate_optional()?;
        pattern.rebuild_text();
        Ok(pattern)
    }

    /// Returns the canonical declaration with encoded literals and named captures.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns the capture names in declaration order.
    pub fn capture_names(&self) -> impl ExactSizeIterator<Item = &str> {
        self.captures.iter().map(|capture| capture.name.as_str())
    }

    /// Returns the model field a capture names, as `slug` in `{post:slug}`.
    pub fn field(&self, capture: &str) -> Option<&str> {
        self.captures
            .iter()
            .find(|candidate| candidate.name == capture)
            .and_then(|capture| capture.field.as_deref())
    }

    /// Sets a capture's constraint from an already compiled expression.
    pub(super) fn apply_constraint(&mut self, name: &str, expression: &str, regex: Regex) -> Result<(), PatternError> {
        apply_constraint(&mut self.captures, name, expression, regex)
    }

    /// Renders the path with a value for each capture, from `value`.
    ///
    /// An optional capture whose value is absent or empty is left out with its
    /// segment.
    pub(super) fn render<'v>(&self, mut value: impl FnMut(&Capture) -> Option<&'v str>) -> Result<String, UrlError> {
        let mut path = String::with_capacity(self.text.len());
        let mut omitted: Option<&str> = None;
        for part in &self.parts {
            match part {
                Part::Literal(literal) => path.push_str(literal),
                Part::Capture(slot) => {
                    let capture = &self.captures[*slot];
                    let given = value(capture).filter(|value| !value.is_empty() || !capture.optional);
                    let Some(given) = given else {
                        if !capture.optional {
                            return Err(UrlError::MissingParameter {
                                name: capture.name.clone(),
                            });
                        }
                        // Optional captures are whole segments: drop the slash
                        // that introduced this one.
                        path.pop();
                        omitted.get_or_insert(&capture.name);
                        continue;
                    };
                    if let Some(omitted) = omitted {
                        return Err(UrlError::OmittedParameter {
                            name: capture.name.clone(),
                            omitted: omitted.to_owned(),
                        });
                    }
                    capture.validate(given)?;
                    write!(path, "{}", encode_parameter(given, capture.catch_all))?;
                }
            }
        }
        if path.is_empty() {
            path.push('/');
        }
        Ok(path)
    }

    /// Returns every path the matcher must recognize, longest first.
    ///
    /// Each trailing optional segment that is left out yields a shorter
    /// variant. All variants belong to one route.
    pub(super) fn variants(&self) -> Vec<Variant> {
        let mut tokens = Vec::with_capacity(self.text.len());
        // The index of the slash that introduces each optional capture.
        let mut cuts = Vec::new();
        for part in &self.parts {
            match part {
                Part::Literal(literal) => tokens.extend(literal.bytes().map(Token::Byte)),
                Part::Capture(slot) => {
                    let capture = &self.captures[*slot];
                    if capture.optional {
                        cuts.push((tokens.len() - 1, *slot));
                    }
                    tokens.push(if capture.catch_all {
                        Token::CatchAll
                    } else {
                        Token::Parameter
                    });
                }
            }
        }
        let mut variants = Vec::with_capacity(cuts.len() + 1);
        for &(cut, arity) in &cuts {
            let shorter = match &tokens[..cut] {
                [] => vec![Token::Byte(b'/')],
                prefix => prefix.to_vec(),
            };
            variants.push(Variant { tokens: shorter, arity });
        }
        variants.push(Variant {
            tokens,
            arity: self.captures.len(),
        });
        variants.reverse();
        variants
    }

    pub(super) fn has_catch_all(&self) -> bool {
        self.captures.iter().any(|capture| capture.catch_all)
    }

    pub(super) fn has_optional(&self) -> bool {
        self.captures.iter().any(|capture| capture.optional)
    }

    /// Counts the constrained captures among the first `arity`.
    pub(super) fn constraint_count(&self, arity: usize) -> usize {
        self.captures[..arity]
            .iter()
            .filter(|capture| capture.constraint.is_some())
            .count()
    }

    /// Compares the constraints of the first `arity` captures of both patterns.
    pub(super) fn same_constraints(&self, other: &Self, arity: usize) -> bool {
        self.captures[..arity]
            .iter()
            .map(|capture| &capture.expression)
            .eq(other.captures[..arity].iter().map(|capture| &capture.expression))
    }

    fn push_literal(&mut self, literal: &str) {
        if literal.is_empty() {
            return;
        }
        let encoded = encode_literal(literal);
        match self.parts.last_mut() {
            Some(Part::Literal(prior)) => prior.push_str(&encoded),
            _ => self.parts.push(Part::Literal(encoded)),
        }
    }

    fn trim_trailing_slashes(&mut self) {
        let only = self.parts.len() == 1;
        if let Some(Part::Literal(literal)) = self.parts.last_mut() {
            let trimmed = literal.trim_end_matches('/').len();
            literal.truncate(trimmed);
            match (literal.is_empty(), only) {
                (true, true) => literal.push('/'),
                (true, false) => {
                    self.parts.pop();
                }
                (false, _) => {}
            }
        }
    }

    fn validate_optional(&self) -> Result<(), PatternError> {
        let mut trailing = false;
        for (index, part) in self.parts.iter().enumerate() {
            match part {
                Part::Capture(slot) => {
                    let capture = &self.captures[*slot];
                    if capture.optional {
                        let whole_segment = matches!(&self.parts[..index], [.., Part::Literal(prior)] if prior.ends_with('/'))
                            && matches!(self.parts.get(index + 1), None | Some(Part::Literal(_)));
                        if !whole_segment {
                            return Err(PatternError::NonterminalOptional {
                                name: capture.name.clone(),
                            });
                        }
                        trailing = true;
                    } else if trailing {
                        return Err(PatternError::NonterminalOptional {
                            name: self.first_optional().to_owned(),
                        });
                    }
                }
                Part::Literal(literal) if trailing && literal != "/" => {
                    return Err(PatternError::NonterminalOptional {
                        name: self.first_optional().to_owned(),
                    });
                }
                Part::Literal(_) => {}
            }
        }
        Ok(())
    }

    fn first_optional(&self) -> &str {
        self.captures
            .iter()
            .find(|capture| capture.optional)
            .map_or("", |capture| capture.name.as_str())
    }

    fn rebuild_text(&mut self) {
        self.text.clear();
        for part in &self.parts {
            match part {
                Part::Literal(literal) => self.text.push_str(literal),
                Part::Capture(slot) => {
                    let capture = &self.captures[*slot];
                    self.text.push('{');
                    if capture.catch_all {
                        self.text.push('*');
                    }
                    self.text.push_str(&capture.name);
                    if let Some(field) = &capture.field {
                        self.text.push(':');
                        self.text.push_str(field);
                    }
                    if capture.optional {
                        self.text.push('?');
                    }
                    self.text.push('}');
                }
            }
        }
    }
}

impl Capture {
    /// Parses a capture body: `name`, `*name`, `name:field`, with an optional trailing `?`.
    pub(super) fn parse(body: &str) -> Result<Self, PatternError> {
        let (body, optional) = body.strip_suffix('?').map_or((body, false), |body| (body, true));
        let (body, catch_all) = body.strip_prefix('*').map_or((body, false), |body| (body, true));
        let (name, field) = body
            .split_once(':')
            .map_or((body, None), |(name, field)| (name, Some(field)));
        if name.is_empty() || name.contains(['/', '*', ':', '?', '{', '}']) {
            return Err(PatternError::InvalidName { name: name.to_owned() });
        }
        if let Some(field) = field {
            if catch_all {
                return Err(PatternError::CatchAllField { name: name.to_owned() });
            }
            let identifier = field.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
                && field.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
            if !identifier {
                return Err(PatternError::InvalidField {
                    name: name.to_owned(),
                    field: field.to_owned(),
                });
            }
        }
        if catch_all && optional {
            return Err(PatternError::OptionalCatchAll { name: name.to_owned() });
        }
        Ok(Self {
            name: name.to_owned(),
            catch_all,
            optional,
            field: field.map(str::to_owned),
            constraint: None,
            expression: None,
        })
    }

    #[inline]
    pub(super) fn matches(&self, value: &str) -> bool {
        self.constraint
            .as_ref()
            .is_none_or(|constraint| constraint.is_match(value))
    }

    /// The constraint's expression, when the capture has one.
    #[inline]
    pub(super) fn expression(&self) -> Option<&str> {
        self.expression.as_deref()
    }

    pub(super) fn validate(&self, value: &str) -> Result<(), UrlError> {
        if value.is_empty() {
            return Err(UrlError::EmptyParameter {
                name: self.name.clone(),
            });
        }
        if !self.matches(value) {
            return Err(UrlError::ConstraintMismatch {
                name: self.name.clone(),
                constraint: self.expression.clone().expect("a failed constraint has an expression"),
            });
        }
        Ok(())
    }
}

/// Sets the constraint of the capture called `name` among `captures`.
pub(super) fn apply_constraint(
    captures: &mut [Capture],
    name: &str,
    expression: &str,
    regex: Regex,
) -> Result<(), PatternError> {
    let capture = captures
        .iter_mut()
        .find(|capture| capture.name == name)
        .ok_or_else(|| PatternError::UnknownCapture { name: name.to_owned() })?;
    capture.constraint = Some(regex);
    capture.expression = Some(expression.to_owned());
    Ok(())
}

/// Joins a group prefix and a declaration the way the router mounts routes.
///
/// Boundary slashes collapse to one, trailing slashes are dropped, and the
/// result always starts with `/`. A child of `/` denotes the prefix itself.
pub(super) fn join(prefix: &str, path: &str) -> String {
    let (prefix, path) = (prefix.trim_matches('/'), path.trim_matches('/'));
    let mut joined = String::with_capacity(prefix.len() + path.len() + 2);
    for segment in [prefix, path] {
        if !segment.is_empty() {
            joined.push('/');
            joined.push_str(segment);
        }
    }
    if joined.is_empty() {
        joined.push('/');
    }
    joined
}

/// Removes the trailing slashes the router ignores from a request path.
#[inline]
pub(super) fn trim_request_path(path: &str) -> &str {
    match path.trim_end_matches('/') {
        "" => "/",
        trimmed => trimmed,
    }
}

/// Returns whether every `?` in a declaration is a capture's optional marker
/// and no `#` appears outside a capture, so the declaration has no query or
/// fragment. Malformed braces are reported later, by the parser.
fn markers_inside_captures(declaration: &str) -> bool {
    let mut depth = 0usize;
    let mut chars = declaration.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' | '}' if chars.peek() == Some(&c) && depth == 0 => {
                chars.next();
            }
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '?' if depth > 0 => {}
            '?' | '#' => return false,
            _ => {}
        }
    }
    true
}

pub(super) fn compile_constraint(expression: &str) -> Result<Regex, regex::Error> {
    // Parsing resolves flags and comments before anchors are added. Appending a
    // textual wrapper would let a trailing verbose-mode comment consume it.
    let expression = regex_syntax::parse(expression).map_err(|error| regex::Error::Syntax(error.to_string()))?;
    if expression.properties().maximum_len() == Some(0) {
        return Err(regex::Error::Syntax(
            "it matches only an empty value, and a capture is never empty".to_owned(),
        ));
    }
    let anchored = Hir::concat(vec![Hir::look(Look::Start), expression, Hir::look(Look::End)]);
    Regex::new(&anchored.to_string())
}

/// Encodes a query-string name or value.
#[inline]
pub(super) fn encode_query(value: &str) -> impl std::fmt::Display + '_ {
    utf8_percent_encode(value, PARAMETER)
}

#[inline]
fn encode_parameter(value: &str, catch_all: bool) -> impl std::fmt::Display + '_ {
    utf8_percent_encode(value, if catch_all { CATCH_ALL } else { PARAMETER })
}

fn encode_literal(literal: &str) -> String {
    let mut output = String::with_capacity(literal.len());
    let bytes = literal.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' && bytes[i + 1].is_ascii_hexdigit() && bytes[i + 2].is_ascii_hexdigit() {
            write!(output, "{}", utf8_percent_encode(&literal[start..i], LITERAL)).expect("writing to a String");
            output.push_str(&literal[i..i + 3]);
            i += 3;
            start = i;
        } else {
            i += 1;
        }
    }
    write!(output, "{}", utf8_percent_encode(&literal[start..], LITERAL)).expect("writing to a String");
    output
}

pub(super) fn absolute_url(path: Uri, origin: &Uri) -> Result<Uri, UrlError> {
    if !matches!(origin.scheme_str(), Some("http" | "https"))
        || !origin
            .authority()
            .is_some_and(|authority| !authority.host().is_empty() && !authority.as_str().contains('@'))
        || origin.query().is_some()
        || !matches!(origin.path(), "" | "/")
    {
        return Err(UrlError::InvalidOrigin { origin: origin.clone() });
    }
    let mut parts = origin.clone().into_parts();
    parts.path_and_query = path.into_parts().path_and_query;
    Ok(Uri::from_parts(parts)?)
}
