use karmaio::io::Stream;

use super::{BodyData, Frame, HttpBody, SizeHint, TrailerHint};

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
    D: Into<BodyData>,
{
    type Data = BodyData;
    type Error = E;

    async fn next_frame(&mut self) -> Result<Option<Frame<BodyData>>, E> {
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

pub(super) struct FrameStream<S>(pub(super) S);

impl<S, D, E> Stream for FrameStream<S>
where
    S: Stream<Item = Result<Frame<D>, E>>,
    D: Into<BodyData>,
{
    type Item = Result<Frame<BodyData>, E>;

    #[inline]
    async fn next(&mut self) -> Option<Self::Item> {
        self.0
            .next()
            .await
            .map(|frame| frame.map(|frame| frame.map_data(Into::into)))
    }
}
