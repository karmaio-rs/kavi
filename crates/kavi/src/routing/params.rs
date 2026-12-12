use std::{
    borrow::Cow,
    iter::{Chain, FusedIterator},
    ops::Range,
    slice,
    str::Utf8Error,
};

use smallvec::SmallVec;

use super::pattern::Capture;

/// Captured values for one recognized request, in capture order.
///
/// Most routes capture few parameters, so they are stored inline.
pub(crate) type Captures = SmallVec<[Param; 4]>;

/// Borrowed decoded route parameters: the domain's captures, then the path's,
/// each in declaration order.
///
/// Values requiring no decoding borrow the original request target. Others
/// borrow decoded strings owned by the request's route. Iteration performs no
/// decoding or allocation. A trailing optional parameter the request left out
/// is not yielded.
#[derive(Clone, Debug)]
pub struct RouteParams<'a> {
    path: &'a str,
    names: Chain<slice::Iter<'a, Capture>, slice::Iter<'a, Capture>>,
    params: slice::Iter<'a, Param>,
}

impl<'a> RouteParams<'a> {
    /// Pairs captured values with the names of the domain's and path's captures.
    ///
    /// Only trailing optional path captures can be left out, so the names of
    /// the values present are the first `params.len()`.
    pub(super) fn new(path: &'a str, domain: &'a [Capture], captures: &'a [Capture], params: &'a [Param]) -> Self {
        let in_path = params.len() - domain.len();
        Self {
            path,
            names: domain.iter().chain(&captures[..in_path]),
            params: params.iter(),
        }
    }
}

impl Default for RouteParams<'_> {
    #[inline]
    fn default() -> Self {
        Self::new("", &[], &[], &[])
    }
}

impl<'a> Iterator for RouteParams<'a> {
    type Item = (&'a str, &'a str);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let capture = self.names.next()?;
        let param = self.params.next()?;
        Some((&capture.name, param.value(self.path)))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.params.size_hint()
    }
}

impl DoubleEndedIterator for RouteParams<'_> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        let capture = self.names.next_back()?;
        let param = self.params.next_back()?;
        Some((&capture.name, param.value(self.path)))
    }
}

impl ExactSizeIterator for RouteParams<'_> {}
impl FusedIterator for RouteParams<'_> {}

/// One captured value: a range of the request path when it needed no
/// decoding, or the decoded string otherwise.
#[derive(Clone, Debug)]
pub(crate) enum Param {
    Path(Range<usize>),
    Decoded(Box<str>),
}

impl Param {
    pub(super) fn decode(path: &str, range: Range<usize>) -> Result<Self, Utf8Error> {
        Ok(
            match percent_encoding::percent_decode_str(&path[range.clone()]).decode_utf8()? {
                Cow::Borrowed(_) => Self::Path(range),
                Cow::Owned(value) => Self::Decoded(value.into_boxed_str()),
            },
        )
    }

    #[inline]
    pub(super) fn borrows_path(&self) -> bool {
        matches!(self, Self::Path(_))
    }

    #[inline]
    pub(super) fn value<'a>(&'a self, path: &'a str) -> &'a str {
        match self {
            Self::Path(range) => &path[range.clone()],
            Self::Decoded(value) => value,
        }
    }
}
