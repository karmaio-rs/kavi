//! Streaming bodies, owned payload segments, and bounded collection.
//!
//! [`Body`] yields [`Bytes`] segments, including received data, which moves
//! through without copying. Empty, buffered, incoming, and file producers use
//! concrete variants; custom producers are erased.
//! [`HttpBody`], frames, collection types, and hints come from Vakya, as the
//! contract a custom body implements. [`BodyError`] is the body-source error,
//! distinct from [`crate::Error`].

pub use vakya::body::{
    Body as HttpBody, ChannelError, ChannelSendError, ChannelTrySendError, CollectError, Collected, Frame, SizeHint,
    TrailerHint,
};
pub use vakya::error::Error as BodyError;

use bytes::{Bytes, BytesMut};
use std::{
    any::Any,
    error::Error as StdError,
    num::NonZeroUsize,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use karmaio::{runtime::CancellationSource, sync::shared::Notify};
use vakya::body::{BodyExt, BoxBody, FileBody, Incoming};

use tracing::Instrument;

use crate::{
    context::{self, Context},
    logging::RequestLine,
};

mod stream;

/// The payload ceiling for loading a request body when no
/// [`body_limit`](crate::http::middleware::body_limit) set one (2 MiB).
///
/// Reading input with [`parse`](super::RequestExt::parse) and the other body
/// methods loads the whole body once, so a body without a ceiling would be
/// buffered without bound. A route that accepts larger bodies raises it with
/// `body_limit`.
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// A payload ceiling exceeded while configuring or consuming a body stream.
#[derive(Debug, thiserror::Error)]
#[error("request payload exceeds {limit} bytes")]
pub struct BodyLimitExceeded {
    /// The maximum allowed payload size.
    pub limit: usize,
}

/// The producing half of [`Body::channel`].
///
/// Send data with `send_data`, then end the body with `finish` or
/// `send_trailers`. Dropping the sender without either fails the body with
/// [`ChannelError::SenderDropped`], so a truncated response is never mistaken
/// for a complete one; `abort` fails it with an I/O error.
pub type BodySender = vakya::body::ChannelSender<Bytes, std::io::Error>;

/// Kavi's owned streaming body with one cumulative payload counter.
///
/// Empty, buffered, native incoming, and file bodies retain concrete producers
/// without per-frame future allocation. Arbitrary producers use Vakya's local erasure.
/// Limits are tightened in place, survive extraction and forwarding, and cover
/// all reads including [`Self::collect`]. Parser settings remain separate.
pub struct Body {
    inner: BodyKind,
    consumed: u64,
    limit: Option<usize>,
    done: bool,
    // Keep dispatch scopes alive for I/O already owned by the returned producer.
    // Drop the producer before these owners; new frame reads do not inherit them.
    dispatch_scopes: Vec<CancellationSource>,
    // The context of the request that produced this response body. It is
    // installed around each frame read and released when the body ends.
    context: Option<Rc<Context>>,
    // Values dropped with the body, such as a file to delete once sent.
    retained: Vec<Box<dyn Any>>,
    // The request's summary line, written once the body has been sent whole,
    // or with a `499` if the body is dropped first.
    line: Option<(RequestLine, u16)>,
}

enum BodyKind {
    Empty,
    Full(Option<Bytes>),
    Incoming(IncomingBody),
    File(Box<FileBody>),
    Custom(BoxBody<'static, Bytes, BodyError>),
}

impl Body {
    fn from_kind(inner: BodyKind) -> Self {
        Self {
            inner,
            consumed: 0,
            limit: None,
            done: false,
            dispatch_scopes: Vec::new(),
            context: None,
            retained: Vec::new(),
            line: None,
        }
    }

    /// Creates an empty body without allocating a producer.
    #[inline]
    pub fn empty() -> Self {
        Self::from_kind(BodyKind::Empty)
    }

    /// Creates a body yielding one byte segment without allocating a producer.
    #[inline]
    pub fn full(bytes: Bytes) -> Self {
        Self::from_kind(BodyKind::Full(Some(bytes)))
    }

    /// Creates a bounded body fed by pushing segments from other local code.
    ///
    /// The sender queues up to `capacity` frames before `send_data` waits for
    /// the connection to consume one, so a slow client applies backpressure.
    /// Both halves are local to the worker thread; spawn the producer with
    /// `karmaio::runtime::spawn_local` and return the body in a response.
    /// `send_data` fails once the body is dropped, for example when the client
    /// disconnects.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use bytes::Bytes;
    /// use kavi::http::{Response, body::Body};
    ///
    /// fn countdown() -> Response {
    ///     let (mut sender, body) = Body::channel(NonZeroUsize::new(4).unwrap());
    ///     karmaio::runtime::spawn_local(async move {
    ///         for n in (1..=3).rev() {
    ///             if sender.send_data(Bytes::from(format!("{n}\n"))).await.is_err() {
    ///                 return;
    ///             }
    ///         }
    ///         sender.finish();
    ///     });
    ///     Response::new(body)
    /// }
    /// ```
    pub fn channel(capacity: NonZeroUsize) -> (BodySender, Self) {
        let (sender, body) = vakya::body::channel(capacity.get());
        (sender, Self::new(body))
    }

    /// Creates a data-only body from a fallible Karmaio stream.
    ///
    /// Chunks convert into [`Bytes`]; owned byte storage moves without copying. Empty chunks are valid. Exhaustion or an error terminates the
    /// body; item-count hints are never interpreted as byte counts. This adapter
    /// produces no trailers and pulls only when another frame is demanded.
    /// A canceled frame wait follows the source stream's cancellation contract.
    /// Use [`Self::from_frame_stream`] to preserve HTTP trailers.
    #[inline]
    pub fn from_stream<S, D, E>(stream: S) -> Self
    where
        S: karmaio::stream::Stream<Item = Result<D, E>> + 'static,
        D: Into<Bytes>,
        E: Into<Box<dyn StdError + 'static>>,
    {
        Self::new(stream::DataStream::new(stream))
    }

    /// Creates a body from a fallible Karmaio stream of HTTP frames.
    ///
    /// Data frames precede at most one trailers frame. Exhaustion or errors
    /// terminate the body. Payloads convert into [`Bytes`]; owned byte storage
    /// moves without copying. The source owns its cancellation behavior.
    #[inline]
    pub fn from_frame_stream<S, D, E>(stream: S) -> Self
    where
        S: karmaio::stream::Stream<Item = Result<Frame<D>, E>> + 'static,
        D: Into<Bytes>,
        E: Into<Box<dyn StdError + 'static>>,
    {
        use karmaio::stream::StreamExt;
        let frames = stream.map(|frame: Result<Frame<D>, E>| frame.map(|frame| frame.map_data(Into::into)));
        Self::new(vakya::body::StreamBody::new(frames))
    }

    /// Streams an owned Karmaio reader using 16 KiB chunks allocated on demand.
    ///
    /// Uses [`vakya::body::ReaderBody`], which retains a pending read across
    /// canceled frame waits. Length is unknown and no trailers are produced.
    /// Recovered unique buffers are recycled without copying. Use [`Self::new`]
    /// with [`vakya::body::ReaderBody::with_chunk_size`] to customize chunk size,
    /// or retain a concrete reader body to use its awaited `into_parts` recovery.
    /// Dropping the erased body preserves buffer safety without certifying I/O
    /// settlement or asynchronous producer cleanup.
    #[inline]
    pub fn from_reader<R: karmaio::io::AsyncRead + 'static>(reader: R) -> Self {
        Self::new(vakya::body::ReaderBody::new(reader))
    }

    /// Erases a custom Vakya producer without copying its payload segments.
    ///
    /// Segments convert into [`Bytes`]. Recycled segments are returned to a
    /// producer whose data type is `Bytes`, or `BytesMut` when the recycled
    /// storage is unique; other producers do not receive recycled segments.
    /// Custom producers and their frame-read futures are boxed; neither needs
    /// `Send` or `Sync`.
    #[inline]
    pub fn new<B>(body: B) -> Self
    where
        B: HttpBody + 'static,
        B::Data: Into<Bytes> + 'static,
        B::Error: Into<Box<dyn StdError + 'static>>,
    {
        Self::from_kind(BodyKind::Custom(CustomBody(body).boxed()))
    }

    /// Streams a positional file extent without erasing the producer.
    ///
    /// Keeps [`FileBody`] as a concrete variant, avoiding the outer erased-body
    /// future allocation on every frame. Recovered unique buffers are recycled
    /// into the underlying reader.
    #[inline]
    pub(crate) fn from_file(body: FileBody) -> Self {
        Self::from_kind(BodyKind::File(Box::new(body)))
    }

    pub(crate) fn from_incoming(body: Incoming, abort: IncomingAbort) -> Self {
        Self::from_kind(BodyKind::Incoming(IncomingBody {
            body: Some(body),
            abort,
        }))
    }

    pub(crate) fn retain_dispatch_scope(&mut self, source: CancellationSource) {
        self.dispatch_scopes.push(source);
    }

    /// Keeps a value alive until the body is dropped.
    pub(crate) fn retain(&mut self, value: Box<dyn Any>) {
        self.retained.push(value);
    }

    /// Replaces the producer with an empty body, keeping the retained values.
    ///
    /// The producer, its dispatch scopes, and its context are released now;
    /// retained values, such as a file to delete once sent, still live until
    /// the empty body is dropped after transmission.
    pub(crate) fn clear(&mut self) {
        let retained = std::mem::take(&mut self.retained);
        let line = self.line.take();
        *self = Self::empty();
        self.retained = retained;
        self.line = line;
    }

    /// Writes the request's summary line with `status` once the body has been sent whole.
    pub(crate) fn attach_line(&mut self, mut line: RequestLine, status: u16) {
        if self.is_end_stream() {
            line.sent(status);
        } else {
            self.line = Some((line, status));
        }
    }

    /// Writes the request's line, if the body has one, as sent whole.
    fn sent(&mut self) {
        if let Some((mut line, status)) = self.line.take() {
            line.set_bytes(self.consumed);
            line.sent(status);
        }
    }

    /// Returns the whole payload when it is already in memory and unread.
    ///
    /// An empty body yields an empty slice, and an unread single segment
    /// yields its bytes. Streaming, file, and partially read bodies yield
    /// `None`.
    pub(crate) fn buffered(&self) -> Option<&[u8]> {
        if self.done || self.consumed > 0 {
            return None;
        }
        match &self.inner {
            BodyKind::Empty => Some(&[]),
            BodyKind::Full(Some(bytes)) => Some(bytes),
            _ => None,
        }
    }

    /// Keeps a request's context installed while this body is read.
    ///
    /// A complete body, one that is empty or a single buffered segment, runs no
    /// application code while it is read, so it is left unchanged and the
    /// context is not retained.
    pub(crate) fn bind_context(&mut self, context: &Rc<Context>) {
        if !self.done && !matches!(self.inner, BodyKind::Empty | BodyKind::Full(_)) {
            self.context = Some(Rc::clone(context));
        }
    }

    /// Tightens the total payload ceiling without replacing the producer.
    ///
    /// The smallest installed ceiling remains effective. Bytes consumed before
    /// this call count toward it. Extraction moves this enforcement with the body;
    /// replacing the body with a new producer starts a separate stream.
    ///
    /// # Errors
    /// Returns [`BodyLimitExceeded`] if consumed bytes or the remaining lower size
    /// bound exceed the ceiling. Failure terminates and releases the producer.
    pub fn limit(&mut self, max_bytes: usize) -> Result<(), BodyLimitExceeded> {
        let limit = self.limit.map_or(max_bytes, |current| current.min(max_bytes));
        self.limit = Some(limit);
        if self.consumed > limit as u64 || self.size_hint().lower() > (limit as u64).saturating_sub(self.consumed) {
            self.terminate();
            return Err(BodyLimitExceeded { limit });
        }
        Ok(())
    }

    /// Returns the installed payload ceiling, if any.
    #[inline]
    pub(crate) fn ceiling(&self) -> Option<usize> {
        self.limit
    }

    /// Returns an ended body standing in for `consumed` bytes already read
    /// elsewhere, keeping `ceiling`.
    ///
    /// A ceiling installed on it later still counts those bytes, so a body
    /// loaded before routing is checked against the route's own limit.
    pub(crate) fn spent(consumed: u64, ceiling: Option<usize>) -> Self {
        let mut body = Self::empty();
        body.consumed = consumed;
        body.limit = ceiling;
        body.done = true;
        body
    }

    /// Collects remaining payload within both the installed and collection limits.
    ///
    /// This consumes the body. Contiguous output is allocated only by collection;
    /// trailers are retained in [`Collected`]. Installed payload ceilings count
    /// earlier reads too, while `max_bytes` covers only this collection.
    ///
    /// # Errors
    /// Returns a producer, payload-limit, collection-limit, framing, or allocation error.
    #[inline]
    pub async fn collect(self, max_bytes: usize) -> Result<Collected, CollectError<BodyError>> {
        vakya::body::BodyExt::collect(self, max_bytes).await
    }

    /// Returns bounds on remaining payload bytes, excluding trailers.
    #[inline]
    pub fn size_hint(&self) -> SizeHint {
        if self.done {
            return SizeHint::with_exact(0);
        }
        match &self.inner {
            BodyKind::Empty | BodyKind::Full(None) => SizeHint::with_exact(0),
            BodyKind::Full(Some(bytes)) => SizeHint::with_exact(bytes.len() as u64),
            BodyKind::Incoming(body) => body.size_hint(),
            BodyKind::File(body) => body.size_hint(),
            BodyKind::Custom(body) => body.size_hint(),
        }
    }

    /// Returns true only when no further data or trailers can be produced.
    #[inline]
    pub fn is_end_stream(&self) -> bool {
        self.done
            || match &self.inner {
                BodyKind::Empty | BodyKind::Full(None) => true,
                BodyKind::Full(Some(_)) => false,
                BodyKind::Incoming(body) => body.is_end_stream(),
                BodyKind::File(body) => body.is_end_stream(),
                BodyKind::Custom(body) => body.is_end_stream(),
            }
    }

    fn terminate(&mut self) {
        self.finish();
        self.inner = BodyKind::Empty;
    }

    /// Marks the body as ended, releases its request context, and writes its line.
    fn finish(&mut self) {
        self.done = true;
        self.context = None;
        self.sent();
    }
}

/// Reads the next frame from one producer.
async fn read_frame(inner: &mut BodyKind) -> Result<Option<Frame<Bytes>>, BodyError> {
    match inner {
        BodyKind::Empty => Ok(None),
        BodyKind::Full(data) => Ok(data.take().map(Frame::data)),
        BodyKind::Incoming(body) => body.next_frame().await,
        BodyKind::File(body) => body
            .next_frame()
            .await
            .map(|frame| frame.map(|frame| frame.map_data(BytesMut::freeze)))
            .map_err(BodyError::from_body),
        BodyKind::Custom(body) => body.next_frame().await,
    }
}

impl HttpBody for Body {
    type Data = Bytes;
    type Error = BodyError;

    async fn next_frame(&mut self) -> Result<Option<Frame<Bytes>>, BodyError> {
        if self.done {
            return Ok(None);
        }
        let span = self
            .line
            .as_ref()
            .and_then(|(line, _)| line.span())
            .unwrap_or_else(tracing::Span::none);
        let result = match &self.context {
            Some(context) => {
                let context = Rc::clone(context);
                context::within(&context, read_frame(&mut self.inner))
                    .instrument(span)
                    .await
            }
            None => read_frame(&mut self.inner).instrument(span).await,
        };
        let frame = match result {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                self.finish();
                return Ok(None);
            }
            Err(error) => {
                self.terminate();
                return Err(error);
            }
        };
        if let Some(data) = frame.data_ref() {
            match self
                .consumed
                .checked_add(data.len() as u64)
                .filter(|total| self.limit.is_none_or(|limit| *total <= limit as u64))
            {
                Some(total) => {
                    self.consumed = total;
                    if let Some((line, _)) = &mut self.line {
                        line.set_bytes(total);
                    }
                }
                None => {
                    if let Ok(data) = frame.into_data() {
                        self.recycle(data);
                    }
                    let error = match self.limit {
                        Some(limit) => std::io::Error::other(BodyLimitExceeded { limit }).into(),
                        None => std::io::Error::other("body payload counter overflowed").into(),
                    };
                    self.terminate();
                    return Err(error);
                }
            }
        }
        if self.is_end_stream() {
            self.finish();
        }
        Ok(Some(frame))
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.size_hint()
    }

    #[inline]
    fn trailer_hint(&self) -> TrailerHint {
        if self.done {
            return TrailerHint::None;
        }
        match &self.inner {
            BodyKind::Empty | BodyKind::Full(_) => TrailerHint::None,
            BodyKind::Incoming(body) => body.trailer_hint(),
            BodyKind::File(body) => body.trailer_hint(),
            BodyKind::Custom(body) => body.trailer_hint(),
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        self.is_end_stream()
    }

    #[inline]
    fn recycle(&mut self, data: Bytes) {
        match &mut self.inner {
            BodyKind::Custom(body) => body.recycle(data),
            BodyKind::File(body) => {
                if let Ok(data) = data.try_into_mut() {
                    body.recycle(data);
                }
            }
            _ => {}
        }
    }
}

impl std::fmt::Debug for Body {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Body")
            .field("size_hint", &self.size_hint())
            .field("is_end_stream", &self.is_end_stream())
            .field("consumed", &self.consumed)
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl From<Bytes> for Body {
    #[inline]
    fn from(bytes: Bytes) -> Self {
        Self::full(bytes)
    }
}
impl From<String> for Body {
    #[inline]
    fn from(value: String) -> Self {
        Self::full(Bytes::from(value))
    }
}
impl From<&'static str> for Body {
    #[inline]
    fn from(value: &'static str) -> Self {
        Self::full(Bytes::from_static(value.as_bytes()))
    }
}
impl From<Vec<u8>> for Body {
    #[inline]
    fn from(value: Vec<u8>) -> Self {
        Self::full(Bytes::from(value))
    }
}
impl Default for Body {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

// Preserve the producer's recycling contract across the segment representation.
struct CustomBody<B>(B);
impl<B> HttpBody for CustomBody<B>
where
    B: HttpBody,
    B::Data: Into<Bytes> + 'static,
    B::Error: Into<Box<dyn StdError + 'static>>,
{
    type Data = Bytes;
    type Error = BodyError;

    async fn next_frame(&mut self) -> Result<Option<Frame<Bytes>>, BodyError> {
        self.0
            .next_frame()
            .await
            .map(|frame| frame.map(|frame| frame.map_data(Into::into)))
            .map_err(BodyError::from_body)
    }
    #[inline]
    fn size_hint(&self) -> SizeHint {
        self.0.size_hint()
    }
    #[inline]
    fn trailer_hint(&self) -> TrailerHint {
        self.0.trailer_hint()
    }
    #[inline]
    fn is_end_stream(&self) -> bool {
        self.0.is_end_stream()
    }
    #[inline]
    fn recycle(&mut self, data: Bytes) {
        if let Some(data) = recover::<B::Data>(data) {
            self.0.recycle(data);
        }
    }
}

/// Recovers a producer's own segment type from recycled bytes without copying.
fn recover<D: 'static>(data: Bytes) -> Option<D> {
    let mut slot = Some(data);
    if let Some(bytes) = (&mut slot as &mut dyn Any).downcast_mut::<Option<D>>() {
        return bytes.take();
    }
    let unique = slot?.try_into_mut().ok();
    (&mut Some(unique?) as &mut dyn Any)
        .downcast_mut::<Option<D>>()
        .and_then(Option::take)
}

struct IncomingBody {
    body: Option<Incoming>,
    abort: IncomingAbort,
}

impl HttpBody for IncomingBody {
    type Data = Bytes;
    type Error = BodyError;

    async fn next_frame(&mut self) -> Result<Option<Frame<Bytes>>, BodyError> {
        let Some(body) = self.body.as_mut() else {
            return Ok(None);
        };
        // The read is a passive channel receive. Vakya's connection retains all
        // submitted transport I/O and settles it when the body is abandoned.
        let result = karmaio::select! {
            biased;
            () = self.abort.cancelled() => None,
            result = body.next_frame() => Some(result),
        };
        match result {
            Some(Ok(Some(frame))) => Ok(Some(frame)),
            Some(result) => {
                self.body = None;
                result.map(|_| None)
            }
            None => {
                self.body = None;
                Err(karmaio::runtime::operation_canceled().into())
            }
        }
    }
    fn size_hint(&self) -> SizeHint {
        self.body.as_ref().map_or(SizeHint::with_exact(0), HttpBody::size_hint)
    }
    fn trailer_hint(&self) -> TrailerHint {
        self.body.as_ref().map_or(TrailerHint::None, HttpBody::trailer_hint)
    }
    fn is_end_stream(&self) -> bool {
        self.body.as_ref().is_none_or(HttpBody::is_end_stream)
    }
}

/// Wakes and abandons a single native incoming stream without owning socket I/O.
///
/// The server installs this private capability in the request's extensions.
/// It contains only a sticky cancellation flag and a thread-safe notification,
/// so it meets Extensions' thread bounds without moving Karmaio-local tokens or
/// I/O across threads. Dropping the handle does not cancel a returned response
/// stream. No application services or request observations are stored here.
#[derive(Clone, Default)]
pub(crate) struct IncomingAbort {
    inner: Arc<Signal>,
}

#[derive(Default)]
struct Signal {
    cancelled: AtomicBool,
    notify: Notify,
}

impl IncomingAbort {
    pub(crate) fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        self.inner.notify.notify_waiters();
    }

    /// Waits for cancellation, which stays set once requested.
    pub(crate) async fn cancelled(&self) {
        // Create the wait before checking the flag so a cancel in between is not lost.
        let notified = self.inner.notify.notified();
        if self.inner.cancelled.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recycled_segments_return_to_their_producer_type_without_copying() {
        let bytes = Bytes::from(b"segment".to_vec());
        let pointer = bytes.as_ptr();
        let recovered = recover::<Bytes>(bytes).expect("bytes producers receive bytes");
        assert_eq!(recovered.as_ptr(), pointer);

        let unique = recover::<BytesMut>(recovered).expect("unique storage becomes mutable");
        assert_eq!(unique.as_ptr(), pointer);

        let shared = unique.freeze();
        let _other = shared.clone();
        assert!(recover::<BytesMut>(shared).is_none(), "shared storage is not recycled");
        assert!(recover::<Vec<u8>>(Bytes::from_static(b"x")).is_none());
    }
}
