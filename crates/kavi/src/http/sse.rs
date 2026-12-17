//! Server-sent event responses over native Karmaio streams.
//!
//! Build events with [`Event`] and return [`EventStream`] from a controller.
//! Text and [`Json`] values convert into unnamed events:
//!
//! ```rust
//! use kavi::http::{Json, sse::{Event, EventStream}};
//!
//! let progress = EventStream::channel(async |sender| {
//!     sender.send(Json([25, 50])).await?;
//!     sender.send(Event::new("done", "Finished")).await?;
//!     Ok::<_, kavi::Error>(())
//! });
//! ```
//!
//! Inactivity comments are sent every 15 seconds by default. Producers own
//! their state but need not be `Send`, `Sync`, or `Unpin`. Only
//! [`EventStream::channel`] spawns a producer task. Source buffering and
//! slow-consumer policy remain application responsibilities.
//!
//! Event IDs allow clients to send `Last-Event-ID` on reconnection; applications
//! own replay and retention. Late source errors terminate the response body and
//! cannot replace the already-sent HTTP status or headers. An invalid event is
//! reported and skipped. Dropping a body preserves runtime buffer safety
//! without certifying producer I/O settlement or asynchronous cleanup. Proxy
//! buffering must also be configured appropriately.

// Event encoding is adapted from Axum's response/sse.rs under the MIT license.
// Copyright (c) 2019–2025 axum Contributors.
// The native completion-owned scheduling implementation is Kavi's own.

use std::{
    error::Error as StdError,
    fmt::Write as _,
    future::{Future, poll_fn},
    io::{self, Write},
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use http::{HeaderValue, header};
use jiff::SignedDuration;
use karmaio::stream::{Stream, StreamExt};

use crate::{
    Error,
    http::{
        Body, Json, Response,
        body::{Error as BodyError, Frame, HttpBody, SizeHint, TrailerHint},
        response::{
            IntoResponse, Invalid,
            channel::{Channel, Sender},
            streamed::reported,
        },
    },
};

/// A server-sent event response (`text/event-stream`).
///
/// Send events from an async closure with [`Self::channel`], or pass a stream
/// to [`Self::new`] or, when it can fail, [`Self::try_new`]:
///
/// ```rust
/// use kavi::http::sse::{Event, EventStream};
///
/// let progress = EventStream::channel(async |sender| {
///     for percent in [25, 50, 100] {
///         sender.send(Event::new("progress", percent.to_string())).await?;
///     }
///     Ok::<_, kavi::Error>(())
/// });
/// ```
///
/// While no event arrives, a comment is sent every 15 seconds so proxies
/// don't close the connection; configure it with [`Self::keep_alive`] or turn
/// it off with [`Self::without_keep_alive`]. A source error ends the response
/// body; it can't replace the already-sent status or headers. Construction
/// and response conversion don't poll the producer or register a timer.
///
/// The stream ends once the server starts shutting down, so it doesn't hold
/// up a deploy. It ends without its final event, so browsers reconnect to the
/// server that replaces this one.
#[must_use]
pub struct EventStream {
    make: Box<dyn FnOnce(Option<KeepAlive>, Option<Bytes>) -> Body>,
    keep_alive: Option<KeepAlive>,
    end: Option<Event>,
}

impl EventStream {
    /// Sends each event of an infallible stream.
    pub fn new<S>(events: S) -> Self
    where
        S: Stream<Item = Event> + 'static,
    {
        Self::from_events(events.map(Ok::<Event, std::convert::Infallible>))
    }

    /// Sends each event of a fallible stream.
    ///
    /// An error is reported and ends the stream without its final event.
    pub fn try_new<S, E>(events: S) -> Self
    where
        S: Stream<Item = Result<Event, E>> + 'static,
        E: Into<crate::Error> + 'static,
    {
        Self::from_events(reported(events))
    }

    /// Sends each event of a stream whose failures were already reported.
    fn from_events<S, E>(events: S) -> Self
    where
        S: Stream<Item = Result<Event, E>> + 'static,
        E: Into<Box<dyn StdError + 'static>>,
    {
        Self {
            make: Box::new(move |keep_alive, end| {
                Body::new(SseBody {
                    source: Source::Idle(events),
                    keep_alive: keep_alive.map(Heartbeat::new),
                    end,
                    stopping: Box::pin(crate::foundation::stopping()),
                })
            }),
            keep_alive: Some(KeepAlive::default()),
            end: None,
        }
    }

    /// Sends the events an async closure sends.
    ///
    /// The closure starts once the response body is first read, carrying the
    /// request's context, and stops at its current await when the client
    /// disconnects; a later [`Sender::send`] fails with
    /// [`ClientGone`](crate::http::ClientGone), which `?` turns into a quiet stop. Any other
    /// error, or a panic, is reported and ends the stream without its final
    /// event.
    pub fn channel<F, E>(produce: F) -> Self
    where
        F: AsyncFnOnce(Sender<Event>) -> Result<(), E> + 'static,
        E: Into<crate::Error> + 'static,
    {
        Self::from_events(Channel::new(produce))
    }

    /// Configures the comments sent while no event arrives.
    ///
    /// Ready source events, errors, and exhaustion take precedence over comments.
    #[inline]
    pub fn keep_alive(mut self, keep_alive: KeepAlive) -> Self {
        self.keep_alive = Some(keep_alive);
        self
    }

    /// Sends no comments while no event arrives.
    #[inline]
    pub fn without_keep_alive(mut self) -> Self {
        self.keep_alive = None;
        self
    }

    /// Sends a final event once the source is exhausted, such as one that
    /// tells the client to close its connection instead of reconnecting.
    #[inline]
    pub fn end_with(mut self, event: Event) -> Self {
        self.end = Some(event);
        self
    }
}

impl IntoResponse for EventStream {
    fn into_response(self) -> Response {
        match self.into_outcome() {
            Ok(response) => response,
            Err(error) => error.into_response(),
        }
    }

    /// Fails with a server error when the keep-alive policy or the final
    /// event is invalid.
    fn into_outcome(self) -> Result<Response, Error> {
        if let Some(failure) = self
            .keep_alive
            .as_ref()
            .and_then(|keep_alive| keep_alive.failure.clone())
        {
            return Err(Error::internal(failure));
        }
        let end = match self.end.map(Event::into_frame).transpose() {
            Ok(end) => end,
            Err(failure) => return Err(Error::internal(failure)),
        };
        let mut response = Response::new((self.make)(self.keep_alive, end));
        let headers = response.headers_mut();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
        Ok(response)
    }
}

impl std::fmt::Debug for EventStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventStream")
            .field("keep_alive", &self.keep_alive)
            .field("end", &self.end)
            .finish_non_exhaustive()
    }
}

/// One UTF-8 server-sent event block.
///
/// Set data, an event name, an ID, retry timing, and comments as needed. Data
/// normalizes CRLF, CR, and LF into separate `data:` lines, preserving empty
/// data and trailing empty lines. A block without data does not dispatch a
/// browser message, but can update its reconnection state or carry comments.
///
/// Building an event never panics. A name, ID, or comment containing a line
/// break, a field set twice, or data that can't be serialized makes the event
/// invalid: an [`EventStream`] reports it and skips it, and the stream goes on.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct Event {
    buffer: BytesMut,
    fields: u8,
    failure: Option<Invalid>,
}

const DATA: u8 = 1;
const EVENT: u8 = 2;
const ID: u8 = 4;
const RETRY: u8 = 8;

impl Event {
    /// Creates an event named `name` carrying `data`, a shorthand for
    /// `Event::default().event(name).data(data)`.
    pub fn new(name: impl AsRef<str>, data: impl AsRef<str>) -> Self {
        Self::default().event(name).data(data)
    }

    /// Creates an event that is invalid for `reason`, which a stream reports
    /// and skips.
    #[cfg(feature = "views")]
    pub(crate) fn invalid(reason: impl Into<String>) -> Self {
        let mut event = Self::default();
        event.fail(reason.into());
        event
    }

    /// Sets the event's data, including an empty string or multiple lines.
    pub fn data(mut self, text: impl AsRef<str>) -> Self {
        if !self.claim(DATA, "the event's data was already set") {
            return self;
        }
        let mut writer = DataWriter::new(self);
        writer
            .write_all(text.as_ref().as_bytes())
            .expect("writing event bytes is infallible");
        writer.finish()
    }

    /// Serializes a value as compact JSON in the event's data fields.
    ///
    /// [`Json`] converts into an unnamed event this way, so
    /// `sender.send(Json(progress))` sends it directly.
    pub fn json_data<T: serde::Serialize>(mut self, value: T) -> Self {
        if !self.claim(DATA, "the event's data was already set") {
            return self;
        }
        let start = self.buffer.len();
        let mut writer = DataWriter::new(self);
        match serde_json::to_writer(&mut writer, &value) {
            Ok(()) => writer.finish(),
            Err(error) => {
                let mut event = writer.event;
                event.buffer.truncate(start);
                event.fail(format!("the event's JSON data can't be serialized: {error}"));
                event
            }
        }
    }

    /// Sets the event name used by the browser's event listener.
    pub fn event(mut self, name: impl AsRef<str>) -> Self {
        if self.claim(EVENT, "the event's name was already set") {
            self.field("event", name.as_ref(), "name");
        }
        self
    }

    /// Sets the event ID; an empty ID resets the client's last event ID.
    pub fn id(mut self, id: impl AsRef<str>) -> Self {
        if !self.claim(ID, "the event's ID was already set") {
            return self;
        }
        let id = id.as_ref();
        if id.contains('\0') {
            self.fail(format!("the event's ID can't contain NUL: `{}`", id.escape_debug()));
            return self;
        }
        self.field("id", id, "ID");
        self
    }

    /// Sets a reconnection delay hint, such as `SignedDuration::from_secs(5)`,
    /// in whole milliseconds. A negative delay makes the event invalid.
    ///
    /// Clients choose their actual reconnection policy.
    pub fn retry(mut self, delay: SignedDuration) -> Self {
        if !self.claim(RETRY, "the event's retry timing was already set") {
            return self;
        }
        if delay.is_negative() {
            self.fail(format!("the event's retry timing can't be negative: {delay:?}"));
            return self;
        }
        writeln!(&mut self.buffer, "retry: {}", delay.as_millis()).expect("writing event bytes is infallible");
        self
    }

    /// Appends a comment line, which does not dispatch a browser message.
    pub fn comment(mut self, text: impl AsRef<str>) -> Self {
        self.field("", text.as_ref(), "comment");
        self
    }

    /// Marks `field` as set, or makes the event invalid when it already was.
    fn claim(&mut self, field: u8, message: &'static str) -> bool {
        if self.fields & field != 0 {
            self.fail(message);
            return false;
        }
        self.fields |= field;
        true
    }

    fn field(&mut self, name: &str, value: &str, label: &str) {
        if memchr::memchr2(b'\r', b'\n', value.as_bytes()).is_some() {
            self.fail(format!(
                "the event's {label} can't contain a line break: `{}`",
                value.escape_debug()
            ));
            return;
        }
        self.buffer.extend_from_slice(name.as_bytes());
        self.buffer.extend_from_slice(b": ");
        self.buffer.extend_from_slice(value.as_bytes());
        self.buffer.extend_from_slice(b"\n");
    }

    /// Keeps the first reason the event is invalid.
    fn fail(&mut self, reason: impl Into<std::borrow::Cow<'static, str>>) {
        if self.failure.is_none() {
            self.failure = Some(Invalid(reason.into()));
        }
    }

    /// The encoded block, or why the event is invalid.
    fn into_frame(mut self) -> Result<Bytes, Invalid> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        self.buffer.extend_from_slice(b"\n");
        Ok(self.buffer.freeze())
    }
}

/// An unnamed event carrying the text as its data.
impl From<String> for Event {
    #[inline]
    fn from(data: String) -> Self {
        Self::default().data(data)
    }
}

/// An unnamed event carrying the text as its data.
impl From<&str> for Event {
    #[inline]
    fn from(data: &str) -> Self {
        Self::default().data(data)
    }
}

/// An unnamed event carrying the value as JSON data.
impl<T: serde::Serialize> From<Json<T>> for Event {
    #[inline]
    fn from(Json(value): Json<T>) -> Self {
        Self::default().json_data(value)
    }
}

// The writer keeps CRLF normalization independent of serializer write boundaries.
// The initial prefix is unconditional so empty data still dispatches an event.
struct DataWriter {
    event: Event,
    pending_cr: bool,
}

impl DataWriter {
    fn new(mut event: Event) -> Self {
        event.buffer.extend_from_slice(b"data: ");
        Self {
            event,
            pending_cr: false,
        }
    }

    fn finish(mut self) -> Event {
        self.event.buffer.extend_from_slice(b"\n");
        self.event
    }
}

impl Write for DataWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut start = 0;
        for (index, &byte) in bytes.iter().enumerate() {
            if self.pending_cr {
                self.pending_cr = false;
                if byte == b'\n' {
                    start = index + 1;
                    continue;
                }
            }
            if byte == b'\r' || byte == b'\n' {
                self.event.buffer.extend_from_slice(&bytes[start..index]);
                self.event.buffer.extend_from_slice(b"\ndata: ");
                self.pending_cr = byte == b'\r';
                start = index + 1;
            }
        }
        self.event.buffer.extend_from_slice(&bytes[start..]);
        Ok(bytes.len())
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Configures SSE comments emitted after a period of inactivity.
///
/// Defaults to an empty comment and a 15-second interval, which every
/// [`EventStream`] uses unless configured with [`EventStream::keep_alive`] or
/// turned off. Time is measured at body production, not as acknowledgement
/// of network delivery.
///
/// An interval that isn't positive, or comment text with a line break, makes
/// the stream respond with a server error instead.
#[derive(Clone, Debug)]
#[must_use]
pub struct KeepAlive {
    interval: Duration,
    comment: Bytes,
    failure: Option<Invalid>,
}

impl KeepAlive {
    /// Creates the default 15-second empty-comment policy without a timer.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Changes the longest time without an event or comment, such as
    /// `SignedDuration::from_secs(30)`.
    pub fn interval(mut self, interval: SignedDuration) -> Self {
        match Duration::try_from(interval) {
            Ok(interval) if !interval.is_zero() && Instant::now().checked_add(interval).is_some() => {
                self.interval = interval;
            }
            _ => self.fail(format!(
                "the keep-alive interval must be positive and finite: {interval:?}"
            )),
        }
        self
    }

    /// Changes the comment text, which doesn't dispatch a browser message.
    pub fn text(mut self, text: impl AsRef<str>) -> Self {
        match Event::default().comment(text).into_frame() {
            Ok(comment) => self.comment = comment,
            Err(failure) => {
                if self.failure.is_none() {
                    self.failure = Some(failure);
                }
            }
        }
        self
    }

    fn fail(&mut self, reason: String) {
        if self.failure.is_none() {
            self.failure = Some(Invalid(reason.into()));
        }
    }
}

impl Default for KeepAlive {
    #[inline]
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(15),
            comment: Bytes::from_static(b":\n\n"),
            failure: None,
        }
    }
}

type NextEvent<S> = Pin<Box<dyn Future<Output = (S, Result<Option<Event>, BodyError>)>>>;

enum Source<S> {
    Idle(S),
    Pending(NextEvent<S>),
    Finished,
}

struct SseBody<S> {
    source: Source<S>,
    keep_alive: Option<Heartbeat>,
    /// A final event, already encoded, sent once the source is exhausted.
    end: Option<Bytes>,
    /// Completes once the worker starts stopping, which ends the stream.
    stopping: Pin<Box<dyn Future<Output = ()>>>,
}

impl<S, E> SseBody<S>
where
    S: Stream<Item = Result<Event, E>> + 'static,
    E: Into<Box<dyn StdError + 'static>>,
{
    fn finish(&mut self) {
        self.source = Source::Finished;
        self.keep_alive = None;
    }

    fn poll_frame(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Frame<Bytes>>, BodyError>> {
        // A stopping worker ends the stream without its final event, so the
        // browser reconnects to a server that is still running.
        if !matches!(self.source, Source::Finished) && self.stopping.as_mut().poll(cx).is_ready() {
            self.finish();
            return Poll::Ready(Ok(None));
        }
        if matches!(self.source, Source::Idle(_)) {
            let Source::Idle(mut stream) = std::mem::replace(&mut self.source, Source::Finished) else {
                unreachable!();
            };
            // Owning the stream avoids self-references and keeps this exact
            // native next() future alive across comments and canceled waits.
            self.source = Source::Pending(Box::pin(async move {
                let next = stream.next().await.transpose().map_err(BodyError::from_body);
                (stream, next)
            }));
        }
        let next = match &mut self.source {
            Source::Pending(next) => next.as_mut().poll(cx),
            Source::Finished => return Poll::Ready(Ok(None)),
            Source::Idle(_) => unreachable!(),
        };
        match next {
            Poll::Ready((stream, Ok(Some(event)))) => {
                self.source = Source::Idle(stream);
                let event = match event.into_frame() {
                    Ok(event) => event,
                    Err(failure) => {
                        // An invalid event is skipped; ask to be polled again
                        // for the next one.
                        crate::report(Error::internal(failure));
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                };
                if let Some(keep_alive) = &mut self.keep_alive
                    && let Err(error) = keep_alive.reset()
                {
                    self.finish();
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok(Some(Frame::data(event))))
            }
            Poll::Ready((_, Ok(None))) => {
                self.finish();
                match self.end.take() {
                    Some(end) => Poll::Ready(Ok(Some(Frame::data(end)))),
                    None => Poll::Ready(Ok(None)),
                }
            }
            Poll::Ready((_, Err(error))) => {
                self.finish();
                Poll::Ready(Err(error))
            }
            Poll::Pending => {
                let Some(keep_alive) = &mut self.keep_alive else {
                    return Poll::Pending;
                };
                match keep_alive.poll(cx) {
                    Poll::Ready(Ok(comment)) => Poll::Ready(Ok(Some(Frame::data(comment)))),
                    Poll::Ready(Err(error)) => {
                        self.finish();
                        Poll::Ready(Err(error))
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

impl<S, E> HttpBody for SseBody<S>
where
    S: Stream<Item = Result<Event, E>> + 'static,
    E: Into<Box<dyn StdError + 'static>>,
{
    type Data = Bytes;
    type Error = BodyError;

    async fn next_frame(&mut self) -> Result<Option<Frame<Bytes>>, BodyError> {
        poll_fn(|cx| self.poll_frame(cx)).await
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        if self.is_end_stream() {
            SizeHint::with_exact(0)
        } else {
            SizeHint::new()
        }
    }

    #[inline]
    fn trailer_hint(&self) -> TrailerHint {
        TrailerHint::None
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        matches!(self.source, Source::Finished)
    }
}

struct Heartbeat {
    config: KeepAlive,
    timer: Option<Pin<Box<dyn Future<Output = ()>>>>,
}

impl Heartbeat {
    fn new(config: KeepAlive) -> Self {
        Self { config, timer: None }
    }

    fn reset(&mut self) -> Result<(), BodyError> {
        let deadline = Instant::now()
            .checked_add(self.config.interval)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "keepalive deadline cannot be represented"))?;
        self.timer = Some(Box::pin(karmaio::time::sleep_until(deadline)));
        Ok(())
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes, BodyError>> {
        if self.timer.is_none()
            && let Err(error) = self.reset()
        {
            return Poll::Ready(Err(error));
        }
        let timer = self.timer.as_mut().expect("keepalive timer was initialized");
        if timer.as_mut().poll(cx).is_pending() {
            return Poll::Pending;
        }
        // Schedule from now rather than catching up on missed intervals.
        match self.reset() {
            Ok(()) => Poll::Ready(Ok(self.config.comment.clone())),
            Err(error) => Poll::Ready(Err(error)),
        }
    }
}
