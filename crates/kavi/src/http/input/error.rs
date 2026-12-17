//! Input failures: fields that don't fit their types, and bodies that can't be read.

use std::fmt;

use serde::{
    Serialize, Serializer,
    de::{self, Expected, Unexpected},
    ser::SerializeMap,
};

use super::path::Chain;
use crate::http::{
    body::{BodyLimitExceeded, CollectError},
    multipart::MultipartError,
};
use crate::validation::message::{Message, humanize};

/// How many fields reading input records messages for, at most.
pub(crate) const MAX_FAILED_FIELDS: usize = 1_000;

/// Input that doesn't fit its type, with messages by field path.
///
/// Reading the body with [`parse`](crate::http::RequestExt::parse) or
/// [`json`](crate::http::RequestExt::json) fails with this error as a
/// `422 Unprocessable Content`; reading the query string with
/// [`query`](crate::http::RequestExt::query) fails with it as a `400 Bad Request`.
/// Fields are named by their dotted path, such as `email` or `items.0.sku`.
/// The rendered failure lists every message under `errors`:
///
/// ```json
/// {"message": "The email field is required.", "errors": {"email": ["The email field is required."]}}
/// ```
///
/// A handler that finds a problem of its own, such as an email address that's
/// already taken, may return one too:
///
/// ```rust
/// use kavi::{Error, http::input::InvalidInput};
///
/// fn taken() -> Error {
///     InvalidInput::new().with("email", "That email address is already taken.").into()
/// }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InvalidInput {
    fields: Vec<(String, Vec<String>)>,
    form: Option<&'static str>,
}

impl InvalidInput {
    /// Creates an empty set of field errors.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a message for `field` and returns the error.
    #[must_use]
    pub fn with(mut self, field: impl Into<String>, message: impl Into<String>) -> Self {
        self.add(field, message);
        self
    }

    /// Adds a message for `field`, after any it already has.
    pub fn add(&mut self, field: impl Into<String>, message: impl Into<String>) {
        let field = field.into();
        let message = message.into();
        match self.fields.iter_mut().find(|(name, _)| *name == field) {
            Some((_, messages)) => messages.push(message),
            None => self.fields.push((field, vec![message])),
        }
    }

    /// Adds every message of `other`, after the messages already here.
    pub fn extend(&mut self, other: InvalidInput) {
        for (field, messages) in other.fields {
            for message in messages {
                self.add(field.clone(), message);
            }
        }
    }

    /// Returns the errors with every field moved under `prefix`, such as
    /// `items.2`, for errors found inside a nested value.
    #[must_use]
    pub(crate) fn nested(mut self, prefix: &str) -> Self {
        if !prefix.is_empty() {
            for (field, _) in &mut self.fields {
                *field = if field.is_empty() {
                    prefix.to_owned()
                } else {
                    format!("{prefix}.{field}")
                };
            }
        }
        self
    }

    /// Removes and returns the messages recorded at `path` and under it.
    #[doc(hidden)]
    #[must_use]
    pub fn take_under(&mut self, path: &str) -> Self {
        let (taken, kept) = std::mem::take(&mut self.fields)
            .into_iter()
            .partition(|(field, _)| is_under(field, path));
        self.fields = kept;
        Self {
            fields: taken,
            form: None,
        }
    }

    /// Names the form the errors belong to, so they're flashed under it.
    ///
    /// Errors from reading a struct with `#[input(form = "..")]` belong to
    /// that form already. Name the form of errors a handler builds itself,
    /// when the page has more than one form.
    #[must_use]
    pub fn for_form(mut self, form: &'static str) -> Self {
        self.form = Some(form);
        self
    }

    /// Returns the form the errors belong to, if they were given one.
    #[inline]
    pub fn form(&self) -> Option<&'static str> {
        self.form
    }

    /// Adds a message while reading input, unless [`MAX_FAILED_FIELDS`]
    /// fields already have one.
    ///
    /// Input holding one bad value in each of many list items would otherwise
    /// build a message for every item. Messages beyond the limit are dropped,
    /// but a set of errors that has one keeps it, so it still shows a failure.
    pub(crate) fn record(&mut self, field: String, message: String) {
        if self.fields.len() >= MAX_FAILED_FIELDS {
            return;
        }
        self.add(field, message);
    }

    /// Adds every message of `other`, as [`Self::record`] does.
    pub(crate) fn absorb(&mut self, other: InvalidInput) {
        for (field, messages) in other.fields {
            for message in messages {
                self.record(field.clone(), message);
            }
        }
    }

    /// Returns whether no field has a message.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Returns each field with its messages, in the order they were added.
    pub fn fields(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.fields
            .iter()
            .map(|(field, messages)| (field.as_str(), messages.as_slice()))
    }

    /// Returns the messages for `field`, which are empty when it has none.
    pub fn messages(&self, field: &str) -> &[String] {
        self.fields
            .iter()
            .find(|(name, _)| name == field)
            .map_or(&[], |(_, messages)| messages.as_slice())
    }
}

impl fmt::Display for InvalidInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut messages = self.fields.iter().flat_map(|(_, messages)| messages);
        let Some(first) = messages.next() else {
            return f.write_str("The given input is invalid.");
        };
        f.write_str(first)?;
        match messages.count() {
            0 => Ok(()),
            1 => f.write_str(" (and 1 more error)"),
            more => write!(f, " (and {more} more errors)"),
        }
    }
}

impl std::error::Error for InvalidInput {}

impl Serialize for InvalidInput {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.fields.len()))?;
        for (field, messages) in &self.fields {
            map.serialize_entry(field, messages)?;
        }
        map.end()
    }
}

impl<'de> de::Deserialize<'de> for InvalidInput {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;

        impl<'de> de::Visitor<'de> for Fields {
            type Value = InvalidInput;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a map of fields to messages")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<InvalidInput, A::Error> {
                let mut errors = InvalidInput::new();
                while let Some((field, messages)) = map.next_entry::<String, Vec<String>>()? {
                    errors.fields.push((field, messages));
                }
                Ok(errors)
            }
        }

        deserializer.deserialize_map(Fields)
    }
}

/// A request body or query string that can't be read as input.
///
/// Each failure has its own status: an unsupported content type is a `415`, a
/// malformed body or field name a `400`, a form over the `input` section's
/// limits a `413`, and a body that was already streamed elsewhere a `500`.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum InputError {
    /// The body's content type isn't one the reader accepts.
    #[error("expected {expected}")]
    UnsupportedType {
        /// What the reader accepts, such as "a JSON body".
        expected: &'static str,
    },
    /// The JSON body doesn't parse.
    #[error("the JSON body doesn't parse: {0}")]
    Json(#[source] serde_json::Error),
    /// A form field's name has unbalanced or misplaced brackets, such as `a[b`.
    #[error("the field name `{0}` is malformed")]
    MalformedKey(String),
    /// A form sent more text fields than the `input` section allows.
    #[error("the form has more than {limit} fields")]
    TooManyFields {
        /// The most fields a form may send.
        limit: usize,
    },
    /// A form uploaded more files than the `input` section allows.
    #[error("the form uploads more than {limit} files")]
    TooManyFiles {
        /// The most files a form may upload.
        limit: usize,
    },
    /// A multipart form's text fields together are larger than the `input` section allows.
    #[error("the form's text fields exceed {limit} bytes")]
    TooMuchText {
        /// The most bytes of text a multipart form may send.
        limit: usize,
    },
    /// The body isn't valid UTF-8 text.
    #[error("the body is not valid UTF-8")]
    NotUtf8,
    /// The body declares more bytes than its ceiling allows.
    #[error(transparent)]
    TooLarge(#[from] BodyLimitExceeded),
    /// The body couldn't be read, or was larger than its ceiling.
    #[error("the body couldn't be read: {0}")]
    Read(#[from] CollectError<crate::http::body::BodyError>),
    /// The multipart body couldn't be parsed or read.
    #[error(transparent)]
    Multipart(#[from] MultipartError),
    /// An upload couldn't be written to its temporary file.
    #[error("an upload couldn't be stored: {0}")]
    Upload(#[source] std::io::Error),
    /// The body was streamed elsewhere, or an earlier read of it failed.
    #[error("{0}")]
    Unavailable(&'static str),
}

/// The kind of value a decoder asked for, which shapes the message when it doesn't fit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expect {
    Boolean,
    Integer,
    Number,
    Text,
    List,
    Object,
    File,
    Choice,
    Value,
}

/// What was wrong with one value.
#[derive(Clone, Debug)]
pub(crate) enum Problem {
    /// The value is missing or null.
    Required,
    /// The value has the wrong type, or doesn't parse as it.
    Mismatch(Option<Expect>),
    /// The value names no variant of an enum.
    UnknownChoice,
    /// The field isn't one the type accepts.
    UnknownField,
    /// A list or tuple has the wrong number of items.
    Length,
    /// A custom deserializer rejected the value.
    Invalid,
}

/// A decoding failure, and where it happened once a decoder locates it.
#[derive(Clone, Debug)]
pub(crate) struct DeError {
    path: Option<String>,
    child: Option<String>,
    problem: Problem,
}

impl DeError {
    /// A failure at a known location.
    pub(crate) fn at(chain: &Chain<'_>, problem: Problem) -> Self {
        Self {
            path: Some(chain.render(None)),
            child: None,
            problem,
        }
    }

    /// A failure at a rendered path.
    pub(crate) fn at_path(path: String, problem: Problem) -> Self {
        Self {
            path: Some(path),
            child: None,
            problem,
        }
    }

    /// A failure whose location the caller supplies later.
    pub(crate) fn unlocated(problem: Problem, child: Option<String>) -> Self {
        Self {
            path: None,
            child,
            problem,
        }
    }

    /// Records where the failure happened, unless an inner decoder already did,
    /// and names the expected kind for a mismatch that didn't.
    #[must_use]
    pub(crate) fn locate(mut self, chain: &Chain<'_>, expect: Option<Expect>) -> Self {
        if self.path.is_none() {
            self.path = Some(chain.render(self.child.as_deref()));
            if let (Problem::Mismatch(kind @ None), Some(_)) = (&mut self.problem, expect) {
                *kind = expect;
            }
        }
        self
    }

    /// Converts the failure into the field error it reports.
    pub(crate) fn into_invalid(self) -> InvalidInput {
        let path = self.path.clone().unwrap_or_default();
        let message = self.problem.message().render(&humanize(&path));
        InvalidInput::new().with(path, message)
    }

    /// Returns where the failure happened, under the path it was found at.
    ///
    /// A failure no decoder located happened at `at`; one a type's visitor
    /// raised for a child, such as a missing field, happened below it.
    pub(crate) fn path_under(&self, at: &str) -> String {
        match (&self.path, &self.child) {
            (Some(path), _) => path.clone(),
            (None, Some(child)) if at.is_empty() => child.clone(),
            (None, Some(child)) => format!("{at}.{child}"),
            (None, None) => at.to_owned(),
        }
    }

    /// Returns what was wrong.
    #[inline]
    pub(crate) fn problem(&self) -> &Problem {
        &self.problem
    }
}

impl fmt::Display for DeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.as_deref().unwrap_or_default();
        f.write_str(&self.problem.message().render(&humanize(path)))
    }
}

impl std::error::Error for DeError {}

impl de::Error for DeError {
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self::unlocated(Problem::Invalid, None)
    }

    fn invalid_type(unexpected: Unexpected<'_>, _: &dyn Expected) -> Self {
        let problem = match unexpected {
            Unexpected::Unit | Unexpected::Option => Problem::Required,
            _ => Problem::Mismatch(None),
        };
        Self::unlocated(problem, None)
    }

    fn invalid_value(_: Unexpected<'_>, _: &dyn Expected) -> Self {
        Self::unlocated(Problem::Mismatch(None), None)
    }

    fn invalid_length(_: usize, _: &dyn Expected) -> Self {
        Self::unlocated(Problem::Length, None)
    }

    fn unknown_variant(_: &str, _: &'static [&'static str]) -> Self {
        Self::unlocated(Problem::UnknownChoice, None)
    }

    fn unknown_field(field: &str, _: &'static [&'static str]) -> Self {
        Self::unlocated(Problem::UnknownField, Some(field.to_owned()))
    }

    fn missing_field(field: &'static str) -> Self {
        Self::unlocated(Problem::Required, Some(field.to_owned()))
    }

    fn duplicate_field(field: &'static str) -> Self {
        Self::unlocated(Problem::Invalid, Some(field.to_owned()))
    }
}

/// Returns whether `field` is `path` or a path inside it.
fn is_under(field: &str, path: &str) -> bool {
    path.is_empty()
        || field
            .strip_prefix(path)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

impl Problem {
    /// The message for the problem, with `:attribute` naming the field.
    pub(crate) fn message(&self) -> Message {
        Message::new(match self {
            Self::Required => "The :attribute field is required.",
            Self::Mismatch(expect) => match expect.unwrap_or(Expect::Value) {
                Expect::Boolean => "The :attribute field must be true or false.",
                Expect::Integer => "The :attribute field must be an integer.",
                Expect::Number => "The :attribute field must be a number.",
                Expect::Text => "The :attribute field must be a string.",
                Expect::List => "The :attribute field must be a list.",
                Expect::Object => "The :attribute field must be an object.",
                Expect::File => "The :attribute field must be a file.",
                Expect::Choice => "The selected :attribute is invalid.",
                Expect::Value => "The :attribute field is invalid.",
            },
            Self::UnknownChoice => "The selected :attribute is invalid.",
            Self::UnknownField => "The :attribute field is not allowed.",
            Self::Length => "The :attribute field has the wrong number of items.",
            Self::Invalid => "The :attribute field is invalid.",
        })
    }

    /// Returns whether the problem is a value that doesn't fit its type, which a
    /// field's `invalid` message replaces.
    pub(crate) fn is_type_mismatch(&self) -> bool {
        !matches!(self, Self::Required | Self::UnknownField)
    }
}
