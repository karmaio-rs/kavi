//! Streaming multipart form extraction and caller-owned upload destinations.
//!
//! Most forms are read into a struct with
//! [`parse`](super::RequestExt::parse), which stores uploads in temporary
//! files. [`Multipart`] instead takes the request's body stream with
//! [`take_body`](super::RequestExt::take_body) and hands over one field at a
//! time, for uploads streamed straight to other storage. Pass
//! [`MultipartLimits`] to [`Multipart::with_limits`] to configure field checks.
//! Use [`body_limit`](crate::http::middleware::body_limit) independently
//! to enforce total payload bytes, including multipart framing.
//! Failures remain typed as [`MultipartError`] and convert into [`crate::Error`].

use crate::{
    Error,
    http::{Body, HeaderMap, Request, RequestExt},
};
use bytes::Bytes;

mod error;
mod parser;
mod peek;

pub(crate) use peek::peek_field;

pub use error::MultipartError;

/// Limits applied to multipart extraction, including skipped fields.
///
/// Keep these parser settings in application configuration and pass them directly
/// to extraction. They do not implement middleware and are never installed in
/// request extensions. Total payload enforcement belongs to
/// [`body_limit`](crate::http::middleware::body_limit); without it there is no total payload ceiling.
/// Defaults are 2 MiB per field and 128 fields.
/// Preambles are limited to 32 KiB and field headers to 64 KiB and 32 headers;
/// transport padding on a boundary is limited to 64 KiB. The parser stops at the
/// closing delimiter without draining the remaining HTTP body; unread epilogue
/// bytes are not counted.
#[derive(Clone, Copy, Debug)]
pub struct MultipartLimits {
    /// Maximum bytes in one field, including files.
    pub field_bytes: usize,
    /// Maximum number of fields, including empty fields.
    pub fields: usize,
}

impl Default for MultipartLimits {
    #[inline]
    fn default() -> Self {
        Self {
            field_bytes: super::body::DEFAULT_BODY_LIMIT,
            fields: 128,
        }
    }
}

/// A streaming multipart request body.
///
/// Only one field can be borrowed at a time. Dropping a field skips its remaining
/// bytes when the next field is requested. Limits also cover skipped fields.
/// Incoming filenames are metadata; they are never used as filesystem paths.
/// Dropping it releases the body without replaying or draining it.
/// Creating it validates the content type and boundary without reading body frames.
///
/// ```rust
/// use kavi::{Error, dispatch::controller, http::{Request, multipart::Multipart}};
///
/// #[controller]
/// async fn upload(request: &mut Request) -> Result<String, Error> {
///     let mut multipart = Multipart::new(request)?;
///     let mut names = Vec::new();
///     while let Some(field) = multipart.next_field().await? {
///         names.extend(field.name().map(str::to_owned));
///     }
///     Ok(names.join(", "))
/// }
/// ```
pub struct Multipart {
    parser: parser::Multipart,
}

impl Multipart {
    /// Takes the request's body stream to read it field by field, with the default limits.
    ///
    /// # Errors
    ///
    /// Returns the error from [`take_body`](RequestExt::take_body) when the body
    /// was already read or taken, [`MultipartError::NoMultipart`] or
    /// [`MultipartError::DecodeContentType`] for an unsupported content type, and
    /// [`MultipartError::NoBoundary`] or [`MultipartError::InvalidBoundary`] for a
    /// missing or invalid boundary. Read errors are returned as fields are consumed.
    pub fn new(request: &mut Request) -> Result<Self, Error> {
        Self::with_limits(request, &MultipartLimits::default())
    }

    /// Takes the request's body stream to read it field by field, within `limits`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::new`].
    pub fn with_limits(request: &mut Request, limits: &MultipartLimits) -> Result<Self, Error> {
        let body = request.take_body()?;
        Ok(Self::from_parts(body, request.headers(), limits)?)
    }

    /// Reads `body` as the multipart form its `Content-Type` header describes.
    pub(crate) fn from_parts(
        body: Body,
        headers: &HeaderMap,
        limits: &MultipartLimits,
    ) -> Result<Self, MultipartError> {
        let boundary = parser::parse_boundary(super::content_type::value(headers))?;
        let constraints = parser::Constraints::new()
            .field_count(limits.fields)
            .size_limit(parser::SizeLimit::new().per_field(limits.field_bytes as u64));
        Ok(Self {
            parser: parser::Multipart::with_constraints(body, boundary, constraints),
        })
    }

    /// Advances to the next field, consuming a dropped previous field if necessary.
    ///
    /// # Errors
    ///
    /// Returns a typed parsing, body-read, or limit error. A parser failure is
    /// terminal; subsequent reads return [`MultipartError::Terminated`].
    pub async fn next_field(&mut self) -> Result<Option<Field<'_>>, MultipartError> {
        Ok(self.parser.next_field().await?.map(|field| Field { field }))
    }
}

/// One borrowed multipart field with streaming and bounded collection operations.
pub struct Field<'a> {
    field: parser::Field<'a>,
}

impl Field<'_> {
    /// Returns the declared field name.
    pub fn name(&self) -> Option<&str> {
        self.field.name()
    }

    /// Returns an untrusted original filename, if supplied.
    pub fn file_name(&self) -> Option<&str> {
        self.field.file_name()
    }

    /// Returns parsed field headers.
    pub fn headers(&self) -> &http::HeaderMap {
        self.field.headers()
    }

    /// Returns the declared content type, if present and valid.
    pub fn content_type(&self) -> Option<&mime::Mime> {
        self.field.content_type()
    }

    /// Returns this field's zero-based position in the multipart stream.
    pub fn index(&self) -> usize {
        self.field.index()
    }

    /// Reads the next field chunk without collecting the entire upload.
    ///
    /// # Errors
    ///
    /// Returns a parsing, body-read, or limit error. Parser failures are terminal.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, MultipartError> {
        self.field.chunk().await
    }

    /// Collects a field within its parser limit and any enforced payload ceiling.
    ///
    /// # Errors
    ///
    /// Returns a parsing, body-read, or limit error.
    pub async fn bytes(self) -> Result<Bytes, MultipartError> {
        self.field.bytes().await
    }

    /// Decodes the remaining field data using its charset, defaulting to UTF-8.
    ///
    /// BOM sniffing is enabled and malformed sequences are replaced with the Unicode replacement character.
    ///
    /// # Errors
    ///
    /// Returns a parsing, body-read, or limit error.
    pub async fn text(self) -> Result<String, MultipartError> {
        self.text_with_charset("utf-8").await
    }

    /// Decodes the remaining field data with a caller-supplied default charset.
    ///
    /// A field's declared `charset` takes precedence over `default_encoding`.
    /// Unknown labels fall back to UTF-8. BOM sniffing is enabled and malformed
    /// sequences are replaced, matching Multra's decoding behavior.
    ///
    /// # Errors
    ///
    /// Returns a parsing, body-read, or limit error.
    pub async fn text_with_charset(self, default_encoding: &str) -> Result<String, MultipartError> {
        let encoding = self.encoding_or(default_encoding);
        let bytes = self.bytes().await?;

        Ok(encoding.decode(&bytes).0.into_owned())
    }

    /// Returns the field's declared charset, or UTF-8.
    pub(crate) fn encoding(&self) -> &'static encoding_rs::Encoding {
        self.encoding_or("utf-8")
    }

    fn encoding_or(&self, default_encoding: &str) -> &'static encoding_rs::Encoding {
        let label = self
            .content_type()
            .and_then(|mime| mime.get_param(mime::CHARSET))
            .map_or(default_encoding, |charset| charset.as_str());
        encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::UTF_8)
    }

    /// Streams this field to a completion-based writer, returning bytes written.
    ///
    /// The caller owns the destination and cleanup policy. A failed or canceled
    /// upload can leave partial output; this method does not commit a file.
    ///
    /// # Errors
    ///
    /// Returns a read or limit error, or [`MultipartError::Write`] if writing fails.
    pub async fn write_to<W: karmaio::io::AsyncWrite>(mut self, writer: &mut W) -> Result<u64, MultipartError> {
        use karmaio::io::AsyncWriteExt;
        let mut total = 0;

        loop {
            karmaio::runtime::coop::consume_budget().await;
            let Some(bytes) = self.chunk().await? else {
                break;
            };

            let len = bytes.len() as u64;
            writer.write_all(bytes).await.0.map_err(MultipartError::Write)?;
            total += len;
        }

        Ok(total)
    }
}
