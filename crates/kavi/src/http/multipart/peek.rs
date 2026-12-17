//! Reading one text field from the start of a multipart body, then replaying the body.

use bytes::{Bytes, BytesMut};
use memchr::memmem;

use super::parser::{self, ContentDisposition};
use crate::http::{
    Body, HeaderMap,
    body::{Frame, HttpBody, SizeHint, TrailerHint},
};

/// How many bytes a peek reads before giving up.
const PEEK_BYTES: usize = 16 * 1024;

/// Returns the text field `name` if it comes before the body's first file,
/// leaving the body to replay everything read.
///
/// Only the start of the body is read, at most 16 KiB, so a field after a
/// file or after that many bytes isn't found. A body that isn't well formed
/// as far as it was read yields `None`; reading it in full reports the problem.
///
/// # Errors
/// Returns the body's read error, after putting back what was read.
pub(crate) async fn peek_field(
    body: &mut Body,
    headers: &HeaderMap,
    name: &str,
) -> Result<Option<String>, crate::http::body::BodyError> {
    let Ok(boundary) = parser::parse_boundary(crate::http::content_type::value(headers)) else {
        return Ok(None);
    };
    let delimiter = format!("--{boundary}");
    let mut rest = std::mem::take(body);
    let ceiling = rest.ceiling();
    let mut read = BytesMut::new();
    let mut trailers = None;
    let mut failure = None;
    let found = loop {
        match scan(&read, delimiter.as_bytes(), name) {
            Scan::Found(value) => break Some(value),
            Scan::Absent => break None,
            Scan::NeedMore if read.len() >= PEEK_BYTES => break None,
            Scan::NeedMore => {}
        }
        match rest.next_frame().await {
            Ok(Some(frame)) => match frame.into_data() {
                Ok(data) => read.extend_from_slice(&data),
                Err(frame) => {
                    trailers = frame.into_trailers().ok();
                    break None;
                }
            },
            Ok(None) => break None,
            Err(error) => {
                failure = Some(error);
                break None;
            }
        }
    };
    let mut replay = Body::new(Replay {
        prefix: (!read.is_empty()).then(|| read.freeze()),
        trailers,
        rest,
    });
    if let Some(ceiling) = ceiling {
        // The replay starts its own count, which covers the same bytes again.
        let _ = replay.limit(ceiling);
    }
    *body = replay;
    match failure {
        Some(error) => Err(error),
        None => Ok(found),
    }
}

/// What the bytes read so far say about the field.
enum Scan {
    Found(String),
    Absent,
    NeedMore,
}

/// Looks for the text field `name` among the parts that precede the first file.
fn scan(read: &[u8], delimiter: &[u8], name: &str) -> Scan {
    let Some(mut position) = memmem::find(read, delimiter) else {
        return Scan::NeedMore;
    };
    loop {
        let after = position + delimiter.len();
        let Some(line_end) = read.get(after..after + 2) else {
            return Scan::NeedMore;
        };
        if line_end == b"--" {
            return Scan::Absent;
        }
        let headers_start = after + 2;
        let Some(headers_end) = memmem::find(&read[headers_start..], b"\r\n\r\n").map(|end| headers_start + end + 4)
        else {
            return Scan::NeedMore;
        };
        let mut raw = [httparse::EMPTY_HEADER; 32];
        let Ok(httparse::Status::Complete((_, parsed))) =
            httparse::parse_headers(&read[headers_start..headers_end], &mut raw)
        else {
            return Scan::Absent;
        };
        let Ok(headers) = parser::convert_raw_headers_to_header_map(parsed) else {
            return Scan::Absent;
        };
        let disposition = ContentDisposition::parse(&headers);
        if disposition.file_name.is_some() {
            return Scan::Absent;
        }
        let mut next = Vec::with_capacity(delimiter.len() + 2);
        next.extend_from_slice(b"\r\n");
        next.extend_from_slice(delimiter);
        let Some(value_end) = memmem::find(&read[headers_end..], &next).map(|end| headers_end + end) else {
            return Scan::NeedMore;
        };
        if disposition.field_name.as_deref() == Some(name) {
            return Scan::Found(String::from_utf8_lossy(&read[headers_end..value_end]).into_owned());
        }
        position = value_end + 2;
    }
}

/// A body that yields bytes already read, then the rest of the original body.
struct Replay {
    prefix: Option<Bytes>,
    trailers: Option<HeaderMap>,
    rest: Body,
}

impl HttpBody for Replay {
    type Data = Bytes;
    type Error = crate::http::body::BodyError;

    async fn next_frame(&mut self) -> Result<Option<Frame<Bytes>>, Self::Error> {
        if let Some(prefix) = self.prefix.take() {
            return Ok(Some(Frame::data(prefix)));
        }
        if let Some(trailers) = self.trailers.take() {
            return Ok(Some(Frame::trailers(trailers)));
        }
        self.rest.next_frame().await
    }

    fn size_hint(&self) -> SizeHint {
        let prefix = self.prefix.as_ref().map_or(0, |prefix| prefix.len() as u64);
        let rest = self.rest.size_hint();
        SizeHint::with_bounds(rest.lower() + prefix, rest.upper().map(|upper| upper + prefix)).unwrap_or_default()
    }

    fn trailer_hint(&self) -> TrailerHint {
        if self.trailers.is_some() {
            TrailerHint::MayHave
        } else {
            HttpBody::trailer_hint(&self.rest)
        }
    }

    fn is_end_stream(&self) -> bool {
        self.prefix.is_none() && self.trailers.is_none() && self.rest.is_end_stream()
    }
}
