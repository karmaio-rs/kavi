use karmaio::stream::Stream;

use super::{Bytes, Frame, HttpBody, SizeHint, TrailerHint};

pub(super) struct DataStream<S> {
    stream: S,
    done: bool,
}

impl<S> DataStream<S> {
    pub(super) fn new(stream: S) -> Self {
        Self { stream, done: false }
    }
}

impl<S, D, E> HttpBody for DataStream<S>
where
    S: Stream<Item = Result<D, E>>,
    D: Into<Bytes>,
{
    type Data = Bytes;
    type Error = E;

    async fn next_frame(&mut self) -> Result<Option<Frame<Bytes>>, E> {
        if self.done {
            return Ok(None);
        }
        match self.stream.next().await {
            Some(Ok(data)) => Ok(Some(Frame::data(data.into()))),
            Some(Err(error)) => {
                self.done = true;
                Err(error)
            }
            None => {
                self.done = true;
                Ok(None)
            }
        }
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        if self.done {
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
        self.done
    }
}
