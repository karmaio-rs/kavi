//! File responses with validators, conditional requests, and byte ranges.
//!
//! [`File`] describes a file on disk; nothing is opened when it is built.
//! When a controller or middleware returns it, the application opens the file
//! with the request in hand, so the response carries a guessed media type,
//! `Content-Length`, `Last-Modified`, and a strong metadata `ETag`, and it
//! honors conditional request headers and a single byte range.
//!
//! ```no_run
//! use kavi::http::File;
//!
//! async fn report() -> File {
//!     File::download("storage/reports/q3.pdf").name("Q3 Report.pdf")
//! }
//! ```
//!
//! A relative path resolves against the application's base path
//! (`APP_BASE_PATH`), not the process's working directory. A missing path or
//! a directory responds with `404`, and an unreadable file with `403`.
//!
//! Preconditions follow RFC 9110 §13.2.2: `If-Match`, `If-Unmodified-Since`,
//! `If-None-Match`, and `If-Modified-Since`. Ranges follow RFC 9110 §14 and are
//! honored only for `GET`; `HEAD` returns the full representation's
//! `Content-Length`. Multiple ranges are ignored for now and served as a full
//! `200` response. On an empty representation, an int-range yields `416` while
//! a non-zero suffix range is ignored and served as `200`.
//!
//! This type performs no path sanitization, routing, or authorization. Never
//! build a path from untrusted input such as a raw file name from the request.

use std::{
    io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use http::{
    HeaderName, HeaderValue, Method, StatusCode,
    header::{
        ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
        CONTENT_TYPE, ETAG, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, IF_UNMODIFIED_SINCE, LAST_MODIFIED,
        RANGE,
    },
};
use karmaio::fs::Metadata;
use mime::Mime;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use vakya::body::FileBody;

use crate::{
    Error,
    http::{Body, Request, Response, response::IntoResponse},
};

use super::{Pending, StatusFixed};

/// The default maximum bytes read per frame.
const DEFAULT_CHUNK: usize = 64 * 1024;

/// The first second that `httpdate` cannot format, immediately after year 9999.
const HTTP_DATE_MAX_SECONDS: u64 = 253_402_300_800;

/// The `X-Content-Type-Options` header name.
const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");

/// Percent-encoding set for RFC 5987 `attr-char`.
const ATTR_CHAR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

/// How a byte range request is handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RangePolicy {
    /// Honor a single satisfiable byte range and ignore multiple ranges.
    #[default]
    Single,
    /// Ignore `Range` entirely and always serve the full representation.
    Ignore,
}

/// An explicit `Content-Disposition` choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// Display the file in the browser when the type supports it.
    Inline,
    /// Prompt the browser to save the file.
    Attachment,
}

/// How the entity tag is produced.
#[derive(Clone, Debug)]
enum EtagMode {
    /// Derive a strong tag from the file length and modification time.
    Auto,
    /// Emit no entity tag.
    None,
    /// Use a caller-supplied, validated entity tag.
    Explicit(HeaderValue),
    /// A caller-supplied tag that isn't a valid entity tag.
    Invalid,
}

/// Where the file comes from.
#[derive(Debug)]
enum Source {
    /// A path, opened when the response is completed.
    Path(PathBuf),
    /// An open handle, and the name its media type is guessed from.
    Handle(Option<std::fs::File>, PathBuf),
}

/// A response that streams a file from disk.
///
/// Build it with [`Self::new`] to display the file, [`Self::download`] to
/// prompt a download, or [`Self::from_file`] for a file that is already open.
/// Building one does no I/O: the application opens the file when the
/// controller or middleware returning it finishes, with the request in hand.
#[derive(Debug)]
#[must_use]
pub struct File {
    source: Source,
    content_type: Option<Mime>,
    content_encoding: Option<HeaderValue>,
    disposition: Option<Disposition>,
    filename: Option<String>,
    cache_control: Option<HeaderValue>,
    etag: EtagMode,
    last_modified: bool,
    nosniff: bool,
    range_policy: RangePolicy,
    chunk_size: usize,
    delete_after_send: bool,
}

impl File {
    /// Serves the file at `path` for the browser to display, with its media
    /// type guessed from the extension.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::from_source(Source::Path(path.into()))
    }

    /// Serves the file at `path` as a download with an attachment disposition.
    ///
    /// The browser saves it under its name on disk unless [`Self::name`]
    /// gives another.
    pub fn download(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let filename = path
            .file_name()
            .and_then(|name| sanitize_filename(&name.to_string_lossy()));
        let mut file = Self::new(path);
        file.disposition = Some(Disposition::Attachment);
        file.filename = filename;
        file
    }

    /// Serves an already-open file, guessing its media type from `name`.
    ///
    /// This suits temporary files whose path is no longer meaningful. `name`
    /// only supplies the media type; call [`Self::name`] to set a download
    /// name. A handle with an operation still in flight can't be handed over,
    /// and responds with a server error.
    pub fn from_file(file: karmaio::fs::File, name: impl Into<PathBuf>) -> Self {
        Self::from_source(Source::Handle(file.try_into_std().ok(), name.into()))
    }

    fn from_source(source: Source) -> Self {
        Self {
            source,
            content_type: None,
            content_encoding: None,
            disposition: None,
            filename: None,
            cache_control: None,
            etag: EtagMode::Auto,
            last_modified: true,
            nosniff: true,
            range_policy: RangePolicy::Single,
            chunk_size: DEFAULT_CHUNK,
            delete_after_send: false,
        }
    }

    /// Overrides the media type used for `Content-Type`, such as for a file
    /// stored without an extension.
    ///
    /// Scriptable types such as HTML, XML, and SVG default to an attachment
    /// disposition unless [`Self::inline`] is called explicitly.
    pub fn content_type(mut self, content_type: Mime) -> Self {
        self.content_type = Some(content_type);
        self
    }

    /// Sets `Content-Encoding` for an already-encoded file.
    ///
    /// The caller is responsible for choosing the encoding and negotiating it
    /// with the client. This type does not inspect `Accept-Encoding` or add
    /// `Vary`.
    pub fn content_encoding(mut self, content_encoding: HeaderValue) -> Self {
        self.content_encoding = Some(content_encoding);
        self
    }

    /// Sets the file name advertised in `Content-Disposition`.
    ///
    /// Path separators, control characters, quotes, and backslashes are replaced
    /// with underscores. Non-ASCII names also emit an RFC 5987 `filename*`
    /// parameter beside an ASCII fallback.
    pub fn name(mut self, name: impl AsRef<str>) -> Self {
        self.filename = sanitize_filename(name.as_ref());
        self
    }

    /// Marks the response as inline, overriding the scriptable-type default.
    pub fn inline(mut self) -> Self {
        self.disposition = Some(Disposition::Inline);
        self
    }

    /// Marks the response as an attachment.
    pub fn attachment(mut self) -> Self {
        self.disposition = Some(Disposition::Attachment);
        self
    }

    /// Selects an explicit `Content-Disposition` disposition.
    pub fn disposition(mut self, disposition: Disposition) -> Self {
        self.disposition = Some(disposition);
        self
    }

    /// Sets `Cache-Control`.
    ///
    /// No cache policy is emitted by default. A controller returning a private
    /// file should choose an explicit policy rather than inheriting a public one.
    pub fn cache_control(mut self, cache_control: HeaderValue) -> Self {
        self.cache_control = Some(cache_control);
        self
    }

    /// Enables or disables `X-Content-Type-Options: nosniff`.
    ///
    /// `nosniff` is enabled by default.
    pub fn nosniff(mut self, enabled: bool) -> Self {
        self.nosniff = enabled;
        self
    }

    /// Uses an explicit entity tag instead of the metadata-derived one.
    ///
    /// The value must be a complete entity tag, including quotes, for example
    /// `"\"v1\""`. An invalid tag responds with a server error. Use
    /// [`Self::no_etag`] to omit the header entirely.
    pub fn etag(mut self, etag: impl AsRef<str>) -> Self {
        let etag = etag.as_ref().trim();
        self.etag = match parse_etag(etag).and(HeaderValue::from_str(etag).ok()) {
            Some(value) => EtagMode::Explicit(value),
            None => EtagMode::Invalid,
        };
        self
    }

    /// Omits the `ETag` header.
    pub fn no_etag(mut self) -> Self {
        self.etag = EtagMode::None;
        self
    }

    /// Omits the `Last-Modified` header.
    pub fn no_last_modified(mut self) -> Self {
        self.last_modified = false;
        self
    }

    /// Selects how `Range` requests are handled.
    pub fn ranges(mut self, range_policy: RangePolicy) -> Self {
        self.range_policy = range_policy;
        self
    }

    /// Sets the maximum bytes read per body frame.
    ///
    /// Sizes larger than `isize::MAX` are clamped to `isize::MAX`.
    pub fn chunk_size(mut self, chunk_size: NonZeroUsize) -> Self {
        self.chunk_size = chunk_size.get().min(isize::MAX as usize);
        self
    }

    /// Deletes the file once its response has been sent or dropped, for a
    /// file generated only for this response.
    ///
    /// Applies to files built from a path. The removal is best effort and
    /// ignores failures.
    pub fn delete_after_send(mut self) -> Self {
        self.delete_after_send = true;
        self
    }

    /// Opens the file and builds its response for `request`.
    pub(crate) async fn complete(mut self, request: &Request) -> Result<Response, Error> {
        let (file, metadata, guessed, delete) = match self.source {
            Source::Path(ref path) => {
                let path = resolve(path);
                let file = karmaio::fs::File::open(&path).await.map_err(map_io_error)?;
                let metadata = file.metadata().await.map_err(map_io_error)?;
                let delete = self.delete_after_send.then(|| DeleteOnDrop(path.clone()));
                (file, metadata, content_type_for_path(&path), delete)
            }
            Source::Handle(ref mut handle, ref name) => {
                let handle = handle.take().ok_or_else(|| Error::internal(BusyHandle))?;
                let file = karmaio::fs::File::from_std(handle).map_err(Error::internal)?;
                let metadata = file.metadata().await.map_err(map_io_error)?;
                (file, metadata, content_type_for_path(name), None)
            }
        };
        if !metadata.is_file() {
            return Err(Error::not_found());
        }
        if matches!(self.etag, EtagMode::Invalid) {
            return Err(Error::internal(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid entity tag",
            )));
        }
        let mut response = self.respond(file, &metadata, guessed, &RequestSnapshot::from_request(request));
        if let Some(delete) = delete {
            response.body_mut().retain(Box::new(delete));
        }
        Ok(response)
    }

    fn respond(
        self,
        file: karmaio::fs::File,
        metadata: &Metadata,
        guessed: Mime,
        request: &RequestSnapshot,
    ) -> Response {
        let len = metadata.len();
        let modified = metadata.modified().ok();
        let Self {
            content_type,
            content_encoding,
            disposition,
            filename,
            cache_control,
            etag,
            last_modified,
            nosniff,
            range_policy,
            chunk_size,
            ..
        } = self;
        let content_type = content_type.unwrap_or(guessed);

        let etag = match etag {
            EtagMode::Auto => modified.and_then(|modified| make_etag(len, modified)),
            EtagMode::None | EtagMode::Invalid => None,
            EtagMode::Explicit(value) => Some(value),
        };
        let last_modified = if last_modified {
            modified.and_then(format_http_date)
        } else {
            None
        };

        if let Some(status) = evaluate_preconditions(request, etag.as_ref(), modified) {
            return conditional_response(status, etag, last_modified, cache_control);
        }

        let mut status = StatusCode::OK;
        let mut start = 0;
        let mut body_len = len;
        let mut content_range = None;

        if request.method == Method::GET
            && range_policy == RangePolicy::Single
            && if_range_matches(request, etag.as_ref(), modified)
            && let Some(range) = &request.range
        {
            match parse_range(range, len) {
                RangeOutcome::Single(first, last) => {
                    status = StatusCode::PARTIAL_CONTENT;
                    start = first;
                    body_len = last - first + 1;
                    content_range = Some(format!("bytes {first}-{last}/{len}"));
                }
                RangeOutcome::Unsatisfiable => {
                    return range_not_satisfiable(len, etag, last_modified, cache_control);
                }
                RangeOutcome::Ignore => {}
            }
        }

        let scriptable = is_scriptable(&content_type);
        let content_type = mime_header(&content_type);

        let body = if request.method == Method::HEAD {
            Body::empty()
        } else {
            match FileBody::from_range(file, start, body_len).map(|body| body.with_chunk_size(chunk_size)) {
                Ok(body) => Body::from_file(body),
                Err(error) => return Error::internal(error).into_response(),
            }
        };

        let mut response = Response::new(body);
        *response.status_mut() = status;
        let headers = response.headers_mut();

        if let Some(content_type) = content_type {
            headers.insert(CONTENT_TYPE, content_type);
        }
        if let Some(content_encoding) = content_encoding {
            headers.insert(CONTENT_ENCODING, content_encoding);
        }
        headers.insert(CONTENT_LENGTH, HeaderValue::from(body_len));
        if let Some(last_modified) = last_modified {
            headers.insert(LAST_MODIFIED, last_modified);
        }
        if let Some(etag) = etag {
            headers.insert(ETAG, etag);
        }
        if let Some(content_range) = content_range
            && let Ok(value) = HeaderValue::from_str(&content_range)
        {
            headers.insert(CONTENT_RANGE, value);
        }
        if range_policy == RangePolicy::Single {
            headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        }
        if let Some(cache_control) = cache_control {
            headers.insert(CACHE_CONTROL, cache_control);
        }
        if nosniff {
            headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
        }
        if let Some(disposition) = content_disposition(disposition, filename.as_deref(), scriptable) {
            headers.insert(CONTENT_DISPOSITION, disposition);
        }
        response.extensions_mut().insert(StatusFixed);
        response
    }
}

impl IntoResponse for File {
    /// Returns a placeholder that the application completes with the request.
    ///
    /// The placeholder's status is fixed, so a surrounding status tuple can't
    /// relabel the status computed from the request. Headers and cookies
    /// added to the placeholder carry over to the completed response.
    fn into_response(self) -> Response {
        let mut response = Response::new(Body::empty());
        response
            .extensions_mut()
            .insert(Pending::File(Arc::new(Mutex::new(Some(self)))));
        response.extensions_mut().insert(StatusFixed);
        response
    }
}

/// Takes the file out of a pending response's shared slot.
pub(super) fn take(slot: &Mutex<Option<File>>) -> Option<File> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Resolves a relative path against the application's base path.
fn resolve(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    crate::paths::base(path).unwrap_or_else(|_| path.to_owned())
}

/// Removes a file when the response body that owns it is dropped.
struct DeleteOnDrop(PathBuf);

impl Drop for DeleteOnDrop {
    fn drop(&mut self) {
        // Unlinking is a short metadata operation; failures are ignored.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A file handle that still had an operation in flight when it was handed over.
#[derive(Debug, thiserror::Error)]
#[error("the file handle has an operation in flight and can't be served")]
struct BusyHandle;

/// A captured request relevant to file semantics.
#[derive(Clone, Debug)]
struct RequestSnapshot {
    method: Method,
    if_match: Vec<HeaderValue>,
    if_unmodified_since: Option<HeaderValue>,
    if_none_match: Vec<HeaderValue>,
    if_modified_since: Option<HeaderValue>,
    if_range: Option<HeaderValue>,
    range: Option<HeaderValue>,
}

impl RequestSnapshot {
    fn from_request(request: &Request) -> Self {
        let headers = request.headers();
        Self {
            method: request.method().clone(),
            if_match: headers.get_all(IF_MATCH).iter().cloned().collect(),
            if_unmodified_since: headers.get(IF_UNMODIFIED_SINCE).cloned(),
            if_none_match: headers.get_all(IF_NONE_MATCH).iter().cloned().collect(),
            if_modified_since: headers.get(IF_MODIFIED_SINCE).cloned(),
            if_range: headers.get(IF_RANGE).cloned(),
            range: headers.get(RANGE).cloned(),
        }
    }
}

fn map_io_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::IsADirectory | io::ErrorKind::NotADirectory => Error::not_found(),
        io::ErrorKind::PermissionDenied => Error::forbidden(),
        _ => Error::internal(error),
    }
}

fn content_type_for_path(path: &Path) -> Mime {
    mime_guess::from_path(path).first_or_octet_stream()
}

pub(super) fn mime_header(mime: &Mime) -> Option<HeaderValue> {
    let mut value = mime.to_string();
    if needs_charset(mime) && mime.get_param(mime::CHARSET).is_none() {
        value.push_str("; charset=utf-8");
    }
    HeaderValue::from_str(&value).ok()
}

fn needs_charset(mime: &Mime) -> bool {
    matches!(
        mime.essence_str(),
        "text/html" | "text/css" | "text/plain" | "text/javascript" | "application/javascript"
    )
}

fn is_scriptable(mime: &Mime) -> bool {
    matches!(
        mime.essence_str(),
        "text/html" | "application/xhtml+xml" | "image/svg+xml" | "text/xml" | "application/xml" | "text/xsl"
    ) || mime
        .suffix()
        .is_some_and(|suffix| suffix.as_str().eq_ignore_ascii_case("xml"))
}

fn make_etag(len: u64, modified: SystemTime) -> Option<HeaderValue> {
    let modified = modified.duration_since(UNIX_EPOCH).ok()?;
    let value = format!("\"{len:x}-{:x}.{:x}\"", modified.as_secs(), modified.subsec_nanos());
    HeaderValue::from_str(&value).ok()
}

fn format_http_date(time: SystemTime) -> Option<HeaderValue> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    if seconds >= HTTP_DATE_MAX_SECONDS {
        return None;
    }
    HeaderValue::from_str(&httpdate::fmt_http_date(time)).ok()
}

fn timestamp_second(time: SystemTime) -> Option<i64> {
    let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(seconds).ok()
}

fn parse_http_date(value: &HeaderValue) -> Option<i64> {
    let text = value.to_str().ok()?;
    let time = httpdate::parse_http_date(text).ok()?;
    timestamp_second(time)
}

fn evaluate_preconditions(
    request: &RequestSnapshot,
    etag: Option<&HeaderValue>,
    modified: Option<SystemTime>,
) -> Option<StatusCode> {
    if !request.if_match.is_empty() {
        if !if_match_matches(&request.if_match, etag) {
            return Some(StatusCode::PRECONDITION_FAILED);
        }
    } else if let Some(value) = &request.if_unmodified_since
        && let (Some(modified), Some(date)) = (modified.and_then(timestamp_second), parse_http_date(value))
        && modified > date
    {
        return Some(StatusCode::PRECONDITION_FAILED);
    }

    if !request.if_none_match.is_empty() {
        if if_none_match_matches(&request.if_none_match, etag) {
            return Some(if is_get_or_head(request) {
                StatusCode::NOT_MODIFIED
            } else {
                StatusCode::PRECONDITION_FAILED
            });
        }
    } else if is_get_or_head(request)
        && let Some(value) = &request.if_modified_since
        && let (Some(modified), Some(date)) = (modified.and_then(timestamp_second), parse_http_date(value))
        && modified <= date
    {
        return Some(StatusCode::NOT_MODIFIED);
    }

    None
}

fn is_get_or_head(request: &RequestSnapshot) -> bool {
    request.method == Method::GET || request.method == Method::HEAD
}

fn if_match_matches(values: &[HeaderValue], etag: Option<&HeaderValue>) -> bool {
    match parse_etag_headers(values) {
        EtagCondition::Any => true,
        EtagCondition::Invalid => false,
        EtagCondition::List(tags) => {
            let Some(etag) = etag.and_then(|value| value.to_str().ok()).and_then(parse_etag) else {
                return false;
            };
            tags.iter()
                .any(|tag| !tag.weak && !etag.weak && tag.opaque == etag.opaque)
        }
    }
}

fn if_none_match_matches(values: &[HeaderValue], etag: Option<&HeaderValue>) -> bool {
    match parse_etag_headers(values) {
        EtagCondition::Any => true,
        EtagCondition::Invalid => false,
        EtagCondition::List(tags) => {
            let Some(etag) = etag.and_then(|value| value.to_str().ok()).and_then(parse_etag) else {
                return false;
            };
            tags.iter().any(|tag| tag.opaque == etag.opaque)
        }
    }
}

/// The combined value of an `If-Match` or `If-None-Match` field.
enum EtagCondition<'a> {
    Any,
    List(Vec<EntityTag<'a>>),
    Invalid,
}

fn parse_etag_headers(values: &[HeaderValue]) -> EtagCondition<'_> {
    if values.len() == 1 && values[0].to_str().ok().is_some_and(|text| text.trim() == "*") {
        return EtagCondition::Any;
    }
    let mut tags = Vec::new();
    for value in values {
        let Ok(text) = value.to_str() else {
            return EtagCondition::Invalid;
        };
        let Some(parsed) = parse_etag_list(text) else {
            return EtagCondition::Invalid;
        };
        tags.extend(parsed);
    }
    if tags.is_empty() {
        EtagCondition::Invalid
    } else {
        EtagCondition::List(tags)
    }
}

fn if_range_matches(request: &RequestSnapshot, etag: Option<&HeaderValue>, modified: Option<SystemTime>) -> bool {
    let Some(value) = &request.if_range else {
        return true;
    };
    let Ok(text) = value.to_str() else {
        return false;
    };
    let text = text.trim();
    if text.starts_with('"') || text.starts_with("W/") {
        let Some(etag) = etag.and_then(|value| value.to_str().ok()).and_then(parse_etag) else {
            return false;
        };
        return parse_etag(text).is_some_and(|tag| !tag.weak && !etag.weak && tag.opaque == etag.opaque);
    }
    let Some(date) = parse_http_date(value) else {
        return false;
    };
    modified.and_then(timestamp_second) == Some(date)
}

struct EntityTag<'a> {
    weak: bool,
    opaque: &'a str,
}

fn parse_etag_list(text: &str) -> Option<Vec<EntityTag<'_>>> {
    let mut tags = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let (tag, next) = parse_etag_prefix(rest)?;
        tags.push(tag);
        rest = next.trim_start();
        if rest.is_empty() {
            break;
        }
        rest = rest.strip_prefix(',')?;
    }
    (!tags.is_empty()).then_some(tags)
}

fn parse_etag(text: &str) -> Option<EntityTag<'_>> {
    let (tag, rest) = parse_etag_prefix(text.trim())?;
    rest.trim().is_empty().then_some(tag)
}

fn parse_etag_prefix(text: &str) -> Option<(EntityTag<'_>, &str)> {
    let (weak, rest) = match text.strip_prefix("W/") {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    let opaque = &rest[..end];
    if opaque.chars().any(|c| c == '"' || c == '\u{7f}' || (c as u32) < 0x20) {
        return None;
    }
    Some((EntityTag { weak, opaque }, &rest[end + 1..]))
}

enum RangeOutcome {
    Ignore,
    Single(u64, u64),
    Unsatisfiable,
}

fn parse_range(value: &HeaderValue, len: u64) -> RangeOutcome {
    let Ok(text) = value.to_str() else {
        return RangeOutcome::Ignore;
    };
    let Some((unit, specs)) = text.split_once('=') else {
        return RangeOutcome::Ignore;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return RangeOutcome::Ignore;
    }
    let mut specs = specs.split(',').map(str::trim);
    let Some(spec) = specs.next() else {
        return RangeOutcome::Ignore;
    };
    if specs.next().is_some() || spec.is_empty() {
        return RangeOutcome::Ignore;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return RangeOutcome::Ignore;
    };
    if first.is_empty() {
        let Some(suffix) = parse_digits(last) else {
            return RangeOutcome::Ignore;
        };
        if suffix == 0 {
            return RangeOutcome::Unsatisfiable;
        }
        if len == 0 {
            // A non-zero suffix is satisfiable on an empty representation, but
            // RFC 9110 §14.2 permits ignoring Range when there is no content.
            return RangeOutcome::Ignore;
        }
        return RangeOutcome::Single(len.saturating_sub(suffix), len - 1);
    }
    let Some(start) = parse_digits(first) else {
        return RangeOutcome::Ignore;
    };
    if last.is_empty() {
        if start >= len {
            return RangeOutcome::Unsatisfiable;
        }
        return RangeOutcome::Single(start, len - 1);
    }
    let Some(end) = parse_digits(last) else {
        return RangeOutcome::Ignore;
    };
    if end < start {
        return RangeOutcome::Ignore;
    }
    if start >= len {
        return RangeOutcome::Unsatisfiable;
    }
    RangeOutcome::Single(start, end.min(len - 1))
}

fn parse_digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // `1*DIGIT` has no upper bound. Saturate rather than reject so oversized
    // numerals cannot cause integer-conversion errors (RFC 9110 §14.1.2).
    Some(text.bytes().fold(0u64, |value, byte| {
        value.saturating_mul(10).saturating_add(u64::from(byte - b'0'))
    }))
}

fn conditional_response(
    status: StatusCode,
    etag: Option<HeaderValue>,
    last_modified: Option<HeaderValue>,
    cache_control: Option<HeaderValue>,
) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if let Some(etag) = etag {
        headers.insert(ETAG, etag);
    }
    if let Some(last_modified) = last_modified {
        headers.insert(LAST_MODIFIED, last_modified);
    }
    if let Some(cache_control) = cache_control {
        headers.insert(CACHE_CONTROL, cache_control);
    }
    if status != StatusCode::NOT_MODIFIED {
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    }
    response.extensions_mut().insert(StatusFixed);
    response
}

fn range_not_satisfiable(
    len: u64,
    etag: Option<HeaderValue>,
    last_modified: Option<HeaderValue>,
    cache_control: Option<HeaderValue>,
) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&format!("bytes */{len}")) {
        headers.insert(CONTENT_RANGE, value);
    }
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    if let Some(etag) = etag {
        headers.insert(ETAG, etag);
    }
    if let Some(last_modified) = last_modified {
        headers.insert(LAST_MODIFIED, last_modified);
    }
    if let Some(cache_control) = cache_control {
        headers.insert(CACHE_CONTROL, cache_control);
    }
    response.extensions_mut().insert(StatusFixed);
    response
}

pub(super) fn content_disposition(
    disposition: Option<Disposition>,
    filename: Option<&str>,
    scriptable: bool,
) -> Option<HeaderValue> {
    let disposition = match disposition {
        Some(disposition) => disposition,
        None if scriptable => Disposition::Attachment,
        None if filename.is_some() => Disposition::Inline,
        None => return None,
    };
    let kind = match disposition {
        Disposition::Inline => "inline",
        Disposition::Attachment => "attachment",
    };
    let Some(filename) = filename else {
        return HeaderValue::from_str(kind).ok();
    };
    let ascii = ascii_filename(filename);
    let value = if filename.is_ascii() && ascii == filename {
        format!("{kind}; filename=\"{ascii}\"")
    } else {
        let encoded = utf8_percent_encode(filename, ATTR_CHAR);
        format!("{kind}; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
    };
    HeaderValue::from_str(&value).ok()
}

pub(super) fn sanitize_filename(filename: &str) -> Option<String> {
    let filename = filename.trim();
    if filename.is_empty() {
        return None;
    }
    let mut value = String::with_capacity(filename.len());
    for c in filename.chars() {
        match c {
            '/' | '\\' | '"' | '\u{7f}' => value.push('_'),
            c if c.is_control() => value.push('_'),
            c => value.push(c),
        }
    }
    let value = value.trim().to_string();
    (!value.is_empty()).then_some(value)
}

fn ascii_filename(filename: &str) -> String {
    let mut value = String::with_capacity(filename.len());
    for c in filename.chars() {
        if c.is_ascii() && !c.is_ascii_control() {
            value.push(c);
        } else {
            value.push('_');
        }
    }
    if value.is_empty() {
        value.push_str("download");
    }
    value
}
