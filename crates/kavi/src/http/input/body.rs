//! The request body, loaded once per request and shared by every read.

use std::{
    cell::{OnceCell, RefCell},
    rc::Rc,
};

use bytes::Bytes;

use super::{
    Input, JsonInput,
    config::InputConfig,
    decode::Decode,
    error::{DeError, Expect, InputError, Problem},
    form::{self, FormProblem, Group},
    form_de,
    json::{self, Failure},
    path::Chain,
    transform::Transforms,
    upload,
};
use crate::{
    Error, context,
    http::{Body, HeaderMap, Request, StatusCode, body::DEFAULT_BODY_LIMIT},
};

/// How a loaded body is encoded, from its `Content-Type` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BodyFormat {
    /// `application/json`, or a type with a `+json` suffix.
    Json,
    /// `application/x-www-form-urlencoded`.
    UrlEncoded,
    /// `multipart/form-data`.
    Multipart,
    /// Anything else, or no content type.
    Other,
}

impl BodyFormat {
    /// Recognizes the format a request's headers declare.
    pub(crate) fn of(headers: &HeaderMap) -> Self {
        let Some(mime) = crate::http::content_type::parse(headers) else {
            return Self::Other;
        };
        match (mime.type_(), mime.subtype(), mime.suffix()) {
            (mime::APPLICATION, mime::JSON, _) | (_, _, Some(mime::JSON)) => Self::Json,
            (mime::APPLICATION, mime::WWW_FORM_URLENCODED, _) => Self::UrlEncoded,
            (mime::MULTIPART, mime::FORM_DATA, _) => Self::Multipart,
            _ => Self::Other,
        }
    }
}

/// A request body read into memory, with its uploads in temporary files.
///
/// The first body read loads it, and every later read in the same request
/// shares it. A custom [`FromRequestBody`](crate::http::extract::FromRequestBody)
/// reader receives it.
pub struct LoadedBody {
    raw: Option<Bytes>,
    format: BodyFormat,
    length: u64,
    form: OnceCell<Result<Group, FormProblem>>,
    max_fields: usize,
}

impl LoadedBody {
    /// Returns the body's exact bytes, or `None` for a multipart body, whose
    /// fields and files were stored as they arrived.
    #[inline]
    pub fn bytes(&self) -> Option<&Bytes> {
        self.raw.as_ref()
    }

    /// Returns how many bytes the body held; for a multipart body, its fields' bytes.
    #[inline]
    pub fn len(&self) -> u64 {
        self.length
    }

    /// Returns whether the body was empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Returns how the body is encoded.
    #[inline]
    pub fn format(&self) -> BodyFormat {
        self.format
    }

    /// Reads a form or a JSON object into `T`, as
    /// [`RequestExt::parse`](crate::http::RequestExt::parse) does, running
    /// `T`'s rules and its `check` hook.
    ///
    /// # Errors
    /// Returns [`InvalidInput`](super::InvalidInput), a `422`, listing every
    /// field that doesn't fit `T` or fails a rule, and an [`InputError`] when
    /// the body can't be read as input: a `415` for a body that is neither a
    /// form nor JSON, and a `400` for malformed JSON or field names.
    pub async fn parse<T: Input>(&self, request: &Request) -> Result<T, Error> {
        let value = match self.format {
            BodyFormat::Json => {
                let starts_object = self
                    .raw
                    .as_deref()
                    .and_then(|raw| raw.iter().find(|byte| !byte.is_ascii_whitespace()))
                    == Some(&b'{');
                if !starts_object {
                    let invalid = DeError::at(&Chain::Root, Problem::Mismatch(Some(Expect::Object)));
                    return Err(invalid.into_invalid().into());
                }
                self.decode_json()?
            }
            BodyFormat::UrlEncoded | BodyFormat::Multipart => self.decode_form(self.form()?)?,
            BodyFormat::Other if self.is_empty() => self.decode_form(&Group::default())?,
            BodyFormat::Other => {
                return Err(InputError::UnsupportedType {
                    expected: "a form or a JSON body",
                }
                .into());
            }
        };
        super::checked(value, request, StatusCode::UNPROCESSABLE_ENTITY).await
    }

    /// Reads JSON of any shape `T` accepts, as
    /// [`RequestExt::json`](crate::http::RequestExt::json) does, running the
    /// rules and `check` hooks of the structs it holds.
    ///
    /// # Errors
    /// Returns [`InvalidInput`](super::InvalidInput), a `422`, when the JSON
    /// doesn't fit `T` or fails a rule, a `415` when the body isn't JSON, and a
    /// `400` when it doesn't parse.
    pub async fn json<T: JsonInput>(&self, request: &Request) -> Result<T, Error> {
        if self.format != BodyFormat::Json {
            return Err(InputError::UnsupportedType {
                expected: "a JSON body",
            }
            .into());
        }
        let value = self.decode_json()?;
        super::checked(value, request, StatusCode::UNPROCESSABLE_ENTITY).await
    }

    fn decode_json<T: Decode>(&self) -> Result<T, Error> {
        let raw = self.raw.as_deref().unwrap_or_default();
        json::decode(raw, Transforms::current()).map_err(|failure| match failure {
            Failure::Field(errors) => errors.into(),
            Failure::Syntax(error) => InputError::Json(error).into(),
        })
    }

    fn decode_form<T: Decode>(&self, group: &Group) -> Result<T, Error> {
        form_de::decode(group, &Transforms::current()).map_err(Error::from)
    }

    /// Returns the form tree, parsing a URL-encoded body on first use.
    fn form(&self) -> Result<&Group, InputError> {
        let parsed = self.form.get_or_init(|| {
            let raw = self.raw.as_deref().unwrap_or_default();
            form::parse_urlencoded(raw, Some(self.max_fields))
        });
        parsed.as_ref().map_err(|problem| problem.clone().into())
    }

    /// Returns the body as old input to flash: a form's fields, without its
    /// files, or a JSON object. Returns `None` for any other body.
    #[cfg(feature = "session")]
    pub(crate) fn old_input(&self) -> Option<serde_json::Map<String, serde_json::Value>> {
        match self.format {
            BodyFormat::Json => match serde_json::from_slice(self.raw.as_deref()?).ok()? {
                serde_json::Value::Object(object) => Some(object),
                _ => None,
            },
            BodyFormat::UrlEncoded | BodyFormat::Multipart => Some(form::to_json(self.form().ok()?)),
            BodyFormat::Other => None,
        }
    }

    /// Returns the top-level `_token` field of a form or JSON body.
    #[cfg(feature = "session")]
    pub(crate) fn token_field(&self) -> Option<String> {
        match self.format {
            BodyFormat::Json => {
                let body: serde_json::Map<String, serde_json::Value> =
                    serde_json::from_slice(self.raw.as_deref()?).ok()?;
                body.get(crate::http::session::TOKEN)?.as_str().map(str::to_owned)
            }
            _ => self.form_text(crate::http::session::TOKEN).map(str::to_owned),
        }
    }

    /// Returns the top-level text field `name` of a form body.
    pub(crate) fn form_text(&self, name: &str) -> Option<&str> {
        match self.format {
            BodyFormat::UrlEncoded | BodyFormat::Multipart => self.form().ok()?.text(name),
            _ => None,
        }
    }
}

/// Where the request's body is, kept in its context.
#[derive(Default)]
struct BodyStore(RefCell<State>);

#[derive(Default)]
enum State {
    /// The stream is still in the request.
    #[default]
    Unread,
    /// Read once; every later read shares it.
    Loaded(Rc<LoadedBody>),
    /// Taken as a stream by `take_body`.
    Streamed,
    /// A load failed or was canceled partway, so the body is gone.
    Failed,
}

/// Returns the request's loaded body, loading it on first use.
///
/// # Errors
/// Returns a `500` outside a unit of work, or when the body was taken as a
/// stream or an earlier load failed; otherwise the error that stopped the load.
pub(crate) async fn load(request: &mut Request) -> Result<Rc<LoadedBody>, Error> {
    let context = context::current()?;
    let store = context.get_or_insert_with(BodyStore::default);
    match &*store.0.borrow() {
        State::Unread => {}
        State::Loaded(body) => return Ok(Rc::clone(body)),
        State::Streamed => return Err(unavailable("the request body was taken as a stream")),
        State::Failed => return Err(unavailable("an earlier read of the request body failed")),
    }
    // Until the load completes, a failure or cancellation leaves the body gone.
    store.0.replace(State::Failed);
    let body = Rc::new(read(request).await?);
    store.0.replace(State::Loaded(Rc::clone(&body)));
    Ok(body)
}

/// Returns the request's body when a read already loaded it.
#[cfg(feature = "session")]
pub(crate) fn loaded() -> Option<Rc<LoadedBody>> {
    let store = context::installed()?.get::<BodyStore>()?;
    match &*store.0.borrow() {
        State::Loaded(body) => Some(Rc::clone(body)),
        _ => None,
    }
}

/// Takes the request's body stream, unless a read already loaded it.
///
/// # Errors
/// Returns a `500` when the body was already loaded, taken, or lost to a failed read.
pub(crate) fn take(request: &mut Request) -> Result<Body, Error> {
    if let Some(context) = context::installed() {
        let store = context.get_or_insert_with(BodyStore::default);
        match store.0.replace(State::Streamed) {
            State::Unread => {}
            previous => {
                let reason = match previous {
                    State::Loaded(_) => "the request body was already read",
                    State::Streamed => "the request body was already taken as a stream",
                    _ => "an earlier read of the request body failed",
                };
                store.0.replace(previous);
                return Err(unavailable(reason));
            }
        }
    }
    Ok(std::mem::take(request.body_mut()))
}

fn unavailable(reason: &'static str) -> Error {
    InputError::Unavailable(reason).into()
}

/// Reads the whole body under its ceiling, leaving a spent body in its place.
async fn read(request: &mut Request) -> Result<LoadedBody, InputError> {
    let mut body = std::mem::take(request.body_mut());
    let ceiling = body.ceiling();
    if ceiling.is_none() {
        // No `body_limit` ran, so the default keeps the load bounded.
        body.limit(DEFAULT_BODY_LIMIT)?;
    }
    let format = BodyFormat::of(request.headers());
    let limits = InputConfig::current();
    let loaded = if format == BodyFormat::Multipart {
        let (group, length) = upload::read_multipart(body, request.headers(), &limits).await?;
        LoadedBody {
            raw: None,
            format,
            length,
            form: OnceCell::from(Ok(group)),
            max_fields: limits.max_fields,
        }
    } else {
        let collected = body.collect(ceiling.unwrap_or(DEFAULT_BODY_LIMIT)).await?;
        let raw = collected.into_parts().0;
        LoadedBody {
            length: raw.len() as u64,
            raw: Some(raw),
            format,
            form: OnceCell::new(),
            max_fields: limits.max_fields,
        }
    };
    *request.body_mut() = Body::spent(loaded.length, ceiling);
    Ok(loaded)
}
