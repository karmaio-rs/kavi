//! Producers that send a streaming response's chunks from a spawned task.

use std::{future::Future, pin::Pin};

use karmaio::{
    stream::Stream,
    sync::local::mpsc::{self, Receiver},
};

use crate::{Error, error::PanicError, foundation::catch_panic};

/// How many sent values may wait for the client before `send` waits.
const CAPACITY: usize = 16;

/// Sends values into a streaming response from its producer.
///
/// Given to the closure of a `channel` constructor, such as
/// [`super::Streamed::channel`]. [`Self::send`] waits while the client is
/// behind, and fails with [`ClientGone`] once it has disconnected, so `?`
/// stops the producer quietly.
#[derive(Debug)]
pub struct Sender<T> {
    inner: mpsc::Sender<Result<T, Aborted>>,
}

impl<T> Sender<T> {
    /// Sends one value to the client, waiting while earlier values are unsent.
    ///
    /// # Errors
    /// Returns [`ClientGone`] once the client has disconnected or the response
    /// was dropped.
    pub async fn send(&self, value: impl Into<T>) -> Result<(), ClientGone> {
        self.inner.send(Ok(value.into())).await.map_err(|_| ClientGone)
    }

    /// Waits until the client has disconnected or the response was dropped.
    pub async fn closed(&self) {
        self.inner.closed().await;
    }
}

/// The client disconnected, or the response was dropped, before a value was sent.
///
/// A producer that returns this error, usually through `?`, stops without the
/// failure being reported.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("the client disconnected before the response finished")]
pub struct ClientGone;

/// The producer failed, so the response ends abruptly.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("the response's producer failed")]
pub(crate) struct Aborted;

type Start = Pin<Box<dyn Future<Output = ()>>>;

/// The values a producer sends, as a stream that starts the producer when first read.
pub(crate) struct Channel<T> {
    start: Option<Start>,
    task: Option<crate::task::JoinHandle<()>>,
    receiver: Receiver<Result<T, Aborted>>,
}

impl<T: 'static> Channel<T> {
    /// Prepares a producer; it is spawned, carrying the current context, when
    /// the response body is first read, and stopped at its current await when
    /// the body is dropped.
    ///
    /// A failure other than [`ClientGone`], or a panic, is reported and ends
    /// the stream with an error, so the client can tell the response was cut
    /// short.
    pub(crate) fn new<F, E>(produce: F) -> Self
    where
        F: AsyncFnOnce(Sender<T>) -> Result<(), E> + 'static,
        E: Into<Error> + 'static,
    {
        let (sender, receiver) = mpsc::channel(CAPACITY);
        let abort = sender.clone();
        let start: Start = Box::pin(async move {
            let error = match catch_panic(produce(Sender { inner: sender })).await {
                Ok(Ok(())) => return,
                Ok(Err(error)) => error.into(),
                Err(payload) => Error::internal(PanicError::from_payload(&*payload)),
            };
            if error.downcast_ref::<ClientGone>().is_none() {
                crate::report(error);
                let _ = abort.send(Err(Aborted)).await;
            }
        });
        Self {
            start: Some(start),
            task: None,
            receiver,
        }
    }
}

impl<T: 'static> Stream for Channel<T> {
    type Item = Result<T, Aborted>;

    async fn next(&mut self) -> Option<Self::Item> {
        if let Some(start) = self.start.take() {
            self.task = Some(crate::task::spawn_local(start));
        }
        self.receiver.next().await
    }
}

// The producer stops at its current await once the response is dropped, such
// as when the client disconnects.
impl<T> Drop for Channel<T> {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}
