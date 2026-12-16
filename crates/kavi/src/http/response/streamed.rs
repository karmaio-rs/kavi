//! Streamed responses: chunks, JSON arrays, and generated downloads.

use std::{convert::Infallible, fmt};

use bytes::Bytes;
use http::{
    HeaderValue,
    header::{CONTENT_DISPOSITION, CONTENT_TYPE},
};
use karmaio::stream::{Stream, StreamExt};
use mime::Mime;

use super::{
    IntoResponse, Invalid,
    channel::{Channel, Sender},
    file::{content_disposition, mime_header, sanitize_filename},
};
use crate::{
    Error,
    http::{Body, Response},
};

/// A response sent in chunks as they are produced, `text/plain` by default.
///
/// Stream from an async closure with [`Self::channel`], or pass an existing
/// stream to [`Self::new`]:
///
/// ```rust
/// use kavi::http::Streamed;
///
/// let deploy = Streamed::channel(async |sender| {
///     for step in ["Building", "Migrating", "Done"] {
///         sender.send(format!("{step}\n")).await?;
///     }
///     Ok::<_, kavi::Error>(())
/// });
/// ```
#[must_use]
pub struct Streamed {
    body: Body,
    content_type: Result<Mime, Invalid>,
}

impl Streamed {
    /// Streams each chunk of an infallible stream.
    pub fn new<S, D>(chunks: S) -> Self
    where
        S: Stream<Item = D> + 'static,
        D: Into<Bytes> + 'static,
    {
        Self::from_body(Body::from_stream(chunks.map(Ok::<D, Infallible>)))
    }

    /// Streams each chunk of a fallible stream.
    ///
    /// A failure is reported and ends the response abruptly, so the client
    /// can tell it was cut short.
    pub fn try_new<S, D, E>(chunks: S) -> Self
    where
        S: Stream<Item = Result<D, E>> + 'static,
        D: Into<Bytes> + 'static,
        E: Into<Error> + 'static,
    {
        Self::from_body(Body::from_stream(reported(chunks)))
    }

    /// Streams the chunks an async closure sends.
    ///
    /// The closure starts once the response body is first read, carrying the
    /// request's context. When the client disconnects, it stops at its current
    /// await, and a later [`Sender::send`] fails with
    /// [`super::ClientGone`], which `?` turns into a quiet stop. Any other
    /// error, or a panic, is reported and ends the response abruptly, so the
    /// client can tell it was cut short.
    pub fn channel<F, E>(produce: F) -> Self
    where
        F: AsyncFnOnce(Sender<Bytes>) -> Result<(), E> + 'static,
        E: Into<Error> + 'static,
    {
        Self::from_body(Body::from_stream(Channel::new(produce)))
    }

    fn from_body(body: Body) -> Self {
        Self {
            body,
            content_type: Ok(mime::TEXT_PLAIN_UTF_8),
        }
    }

    /// Sets the media type, such as `"text/markdown"`. A media type that
    /// doesn't parse responds with a server error.
    pub fn content_type(mut self, content_type: impl AsRef<str>) -> Self {
        if self.content_type.is_ok() {
            self.content_type = super::parse_media_type(content_type.as_ref());
        }
        self
    }
}

impl IntoResponse for Streamed {
    /// Responds with the chunks as they're produced, telling proxies such as
    /// nginx not to buffer them with `X-Accel-Buffering: no`.
    fn into_response(self) -> Response {
        match self.into_outcome() {
            Ok(response) => response,
            Err(error) => error.into_response(),
        }
    }

    fn into_outcome(self) -> Result<Response, Error> {
        let content_type = self.content_type.map_err(Error::internal)?;
        let mut response = Response::new(self.body);
        let headers = response.headers_mut();
        if let Some(value) = mime_header(&content_type) {
            headers.insert(CONTENT_TYPE, value);
        }
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
        Ok(response)
    }
}

impl fmt::Debug for Streamed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Streamed")
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

/// A JSON array sent one item at a time, as the items arrive.
///
/// ```rust
/// use kavi::http::JsonStream;
///
/// let numbers = JsonStream::new(karmaio::stream::iter([1, 2, 3])); // [1,2,3]
/// let wrapped = JsonStream::new(karmaio::stream::iter([1, 2, 3])).key("numbers"); // {"numbers":[1,2,3]}
/// ```
///
/// When an item fails to arrive or to serialize, the error is reported and the
/// response ends abruptly, so the client sees incomplete JSON rather than a
/// list that looks finished.
#[must_use]
pub struct JsonStream {
    make: Box<dyn FnOnce(Option<String>) -> Body>,
    key: Option<String>,
}

impl JsonStream {
    /// Streams the items of an infallible stream.
    pub fn new<S, T>(items: S) -> Self
    where
        S: Stream<Item = T> + 'static,
        T: serde::Serialize + 'static,
    {
        Self::try_new(items.map(Ok::<T, Infallible>))
    }

    /// Streams the items of a fallible stream, such as a query cursor.
    pub fn try_new<S, T, E>(items: S) -> Self
    where
        S: Stream<Item = Result<T, E>> + 'static,
        T: serde::Serialize + 'static,
        E: Into<Error> + 'static,
    {
        Self {
            make: Box::new(move |key| {
                Body::from_stream(JsonArray {
                    items,
                    key,
                    state: State::Start,
                })
            }),
            key: None,
        }
    }

    /// Wraps the array in an object under `key`, as in `{"users":[…]}`.
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.key = Some(key.into());
        self
    }
}

impl IntoResponse for JsonStream {
    fn into_response(self) -> Response {
        let mut response = Response::new((self.make)(self.key));
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        response
    }
}

impl fmt::Debug for JsonStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JsonStream")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

enum State {
    Start,
    First,
    Rest,
    Done,
}

struct JsonArray<S> {
    items: S,
    key: Option<String>,
    state: State,
}

/// A failure that ended a streamed response after it was reported.
#[derive(Debug, thiserror::Error)]
#[error("the streamed response ended early")]
pub(crate) struct Interrupted;

/// Reports each failure of a fallible stream, ending the response it feeds.
pub(crate) fn reported<S, T, E>(items: S) -> impl Stream<Item = Result<T, Interrupted>>
where
    S: Stream<Item = Result<T, E>>,
    E: Into<Error>,
{
    items.map(|item| {
        item.map_err(|error| {
            crate::report(error);
            Interrupted
        })
    })
}

impl<S, T, E> Stream for JsonArray<S>
where
    S: Stream<Item = Result<T, E>>,
    T: serde::Serialize,
    E: Into<Error>,
{
    type Item = Result<Bytes, Interrupted>;

    async fn next(&mut self) -> Option<Self::Item> {
        match self.state {
            State::Start => {
                self.state = State::First;
                let prefix = match &self.key {
                    Some(key) => format!("{{{}:[", serde_json::Value::String(key.clone())),
                    None => "[".to_owned(),
                };
                return Some(Ok(Bytes::from(prefix)));
            }
            State::Done => return None,
            State::First | State::Rest => {}
        }
        let item = match self.items.next().await {
            Some(Ok(item)) => item,
            Some(Err(error)) => return Some(Err(self.interrupt(error.into()))),
            None => {
                self.state = State::Done;
                let suffix = if self.key.is_some() { "]}" } else { "]" };
                return Some(Ok(Bytes::from_static(suffix.as_bytes())));
            }
        };
        let mut chunk = match self.state {
            State::Rest => b",".to_vec(),
            _ => Vec::new(),
        };
        if let Err(error) = serde_json::to_writer(&mut chunk, &item) {
            return Some(Err(self.interrupt(Error::internal(error))));
        }
        self.state = State::Rest;
        Some(Ok(Bytes::from(chunk)))
    }
}

impl<S> JsonArray<S> {
    fn interrupt(&mut self, error: Error) -> Interrupted {
        self.state = State::Done;
        crate::report(error);
        Interrupted
    }
}

/// Generated content offered as a download, with its media type guessed from
/// the file name.
///
/// ```rust
/// use kavi::http::Download;
///
/// let export = Download::new("users.csv", "name,email\nTaylor,taylor@example.com\n");
/// ```
///
/// For a large export, stream the chunks with [`Self::stream`], or
/// [`Self::try_stream`] when producing them can fail.
#[must_use]
pub struct Download {
    name: String,
    body: Body,
    content_type: Result<Mime, Invalid>,
}

impl Download {
    /// Offers `contents` as a download named `name`.
    pub fn new(name: impl Into<String>, contents: impl Into<Body>) -> Self {
        let name = name.into();
        let content_type = mime_guess::from_path(&name).first_or_octet_stream();
        Self {
            name,
            body: contents.into(),
            content_type: Ok(content_type),
        }
    }

    /// Offers the chunks of an infallible stream as a download.
    pub fn stream<S, D>(name: impl Into<String>, chunks: S) -> Self
    where
        S: Stream<Item = D> + 'static,
        D: Into<Bytes> + 'static,
    {
        Self::new(name, Body::from_stream(chunks.map(Ok::<D, Infallible>)))
    }

    /// Offers the chunks of a fallible stream as a download, such as rows
    /// read from a query cursor.
    ///
    /// A failure is reported and ends the response abruptly, so the browser
    /// marks the download as failed rather than saving a file that looks
    /// complete.
    pub fn try_stream<S, D, E>(name: impl Into<String>, chunks: S) -> Self
    where
        S: Stream<Item = Result<D, E>> + 'static,
        D: Into<Bytes> + 'static,
        E: Into<Error> + 'static,
    {
        Self::new(name, Body::from_stream(reported(chunks)))
    }

    /// Overrides the media type guessed from the name, such as `"text/csv"`.
    /// A media type that doesn't parse responds with a server error.
    pub fn content_type(mut self, content_type: impl AsRef<str>) -> Self {
        if self.content_type.is_ok() {
            self.content_type = super::parse_media_type(content_type.as_ref());
        }
        self
    }
}

impl IntoResponse for Download {
    fn into_response(self) -> Response {
        match self.into_outcome() {
            Ok(response) => response,
            Err(error) => error.into_response(),
        }
    }

    fn into_outcome(self) -> Result<Response, Error> {
        let content_type = self.content_type.map_err(Error::internal)?;
        let mut response = Response::new(self.body);
        let headers = response.headers_mut();
        if let Some(value) = mime_header(&content_type) {
            headers.insert(CONTENT_TYPE, value);
        }
        let name = sanitize_filename(&self.name);
        if let Some(value) = content_disposition(Some(super::Disposition::Attachment), name.as_deref(), false) {
            headers.insert(CONTENT_DISPOSITION, value);
        }
        Ok(response)
    }
}

impl fmt::Debug for Download {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Download")
            .field("name", &self.name)
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}
