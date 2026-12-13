//! Uploaded files: temporary files filled while a multipart body loads.

use std::{
    cell::RefCell,
    fmt,
    hash::BuildHasher,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

use bytes::{Bytes, BytesMut};
use karmaio::io::AsyncWriteAtExt;
use serde::de::{self, Deserialize, Deserializer, Visitor};

use super::{
    config::InputConfig,
    error::InputError,
    form::{self, Group, Node},
};
use crate::http::{
    Body, HeaderMap,
    multipart::{Field, Multipart, MultipartLimits},
};

/// How many leading bytes are kept to recognize a file's type.
const SNIFF_BYTES: usize = 8 * 1024;

/// A file uploaded with a multipart form, kept in a temporary file.
///
/// Read it into an input struct as an `UploadedFile`, `Option<UploadedFile>`,
/// or `Vec<UploadedFile>` field:
///
/// ```rust
/// use kavi::http::input::{Input, UploadedFile};
///
/// #[derive(Input)]
/// struct UpdateProfile {
///     name: String,
///     avatar: Option<UploadedFile>,
/// }
/// ```
///
/// The temporary file is deleted when the last handle drops, so a clone moved
/// into background work can still read it after the response. The client's
/// file name and content type are whatever the browser sent; they're never
/// used as a path, and only [`content_type`](Self::content_type) and
/// [`extension`](Self::extension), recognized from the file's first bytes, can
/// be trusted to describe it.
#[derive(Clone)]
pub struct UploadedFile(Rc<Upload>);

struct Upload {
    path: TempPath,
    client_name: String,
    client_content_type: Option<String>,
    sniffed: Option<infer::Type>,
    size: u64,
}

impl UploadedFile {
    /// Returns the file's name as the client sent it, which may be empty.
    #[inline]
    pub fn client_name(&self) -> &str {
        &self.0.client_name
    }

    /// Returns the extension of the client's file name, such as `png`.
    pub fn client_extension(&self) -> Option<&str> {
        Path::new(&self.0.client_name).extension()?.to_str()
    }

    /// Returns the content type the client declared for the file.
    #[inline]
    pub fn client_content_type(&self) -> Option<&str> {
        self.0.client_content_type.as_deref()
    }

    /// Returns the content type recognized from the file's first bytes, such as `image/png`.
    ///
    /// Text formats, such as CSV, have no signature, so they return `None`.
    #[inline]
    pub fn content_type(&self) -> Option<&str> {
        self.0.sniffed.map(|kind| kind.mime_type())
    }

    /// Returns the extension for the type recognized from the file's first bytes, such as `png`.
    #[inline]
    pub fn extension(&self) -> Option<&str> {
        self.0.sniffed.map(|kind| kind.extension())
    }

    /// Returns the file's size in bytes.
    #[inline]
    pub fn size(&self) -> u64 {
        self.0.size
    }

    /// Returns the path of the temporary file.
    ///
    /// The file is deleted when the last handle drops; move it elsewhere to keep it.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.0.path.0
    }

    /// Reads the whole file into memory.
    ///
    /// # Errors
    /// Returns the error from reading the temporary file.
    pub async fn bytes(&self) -> io::Result<Vec<u8>> {
        karmaio::fs::read(self.path()).await
    }
}

impl fmt::Debug for UploadedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadedFile")
            .field("client_name", &self.0.client_name)
            .field("client_content_type", &self.0.client_content_type)
            .field("content_type", &self.content_type())
            .field("size", &self.0.size)
            .field("path", &self.0.path.0)
            .finish()
    }
}

/// The name an upload is requested by, so only the form decoder can hand one over.
pub(crate) const MARKER: &str = "$kavi::UploadedFile";

thread_local! {
    /// The file the form decoder is handing to the `UploadedFile` being deserialized.
    static OFFERED: RefCell<Option<UploadedFile>> = const { RefCell::new(None) };
}

/// Hands `file` to the `UploadedFile` the decoder is about to visit.
pub(crate) fn offer(file: UploadedFile) {
    OFFERED.set(Some(file));
}

impl<'de> Deserialize<'de> for UploadedFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Receive;

        impl Visitor<'_> for Receive {
            type Value = UploadedFile;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an uploaded file")
            }

            fn visit_unit<E: de::Error>(self) -> Result<UploadedFile, E> {
                OFFERED
                    .take()
                    .ok_or_else(|| E::invalid_type(de::Unexpected::Other("a value"), &self))
            }
        }

        deserializer.deserialize_newtype_struct(MARKER, Receive)
    }
}

/// A temporary file, deleted when dropped.
struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        // The file may already be gone, moved away by the application.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Creates a new, uniquely named temporary file.
async fn create_temp() -> io::Result<(TempPath, karmaio::fs::File)> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let directory = std::env::temp_dir();
    loop {
        // A random key per process keeps names unpredictable to other users of the directory.
        let unique = std::hash::RandomState::new().hash_one(COUNTER.fetch_add(1, Ordering::Relaxed));
        let path = directory.join(format!("kavi-upload-{}-{unique:016x}", std::process::id()));
        match karmaio::fs::File::create_new(&path).await {
            Ok(file) => return Ok((TempPath(path), file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Reads a multipart body into a form tree, streaming files to temporary files.
///
/// Returns the tree and the number of bytes the fields held.
pub(crate) async fn read_multipart(
    body: Body,
    headers: &HeaderMap,
    limits: &InputConfig,
) -> Result<(Group, u64), InputError> {
    // Counts and sizes are checked below against the `input` section, and the
    // body's own ceiling bounds the rest.
    let unbounded = MultipartLimits {
        field_bytes: usize::MAX,
        fields: usize::MAX,
    };
    let mut multipart = Multipart::from_parts(body, headers, &unbounded)?;
    let mut group = Group::default();
    let (mut fields, mut files, mut text, mut total) = (0, 0, 0, 0);
    while let Some(field) = multipart.next_field().await? {
        let Some(name) = field.name().filter(|name| !name.is_empty()).map(str::to_owned) else {
            continue;
        };
        let segments = form::parse_key(&name)?;
        let node = if field.file_name().is_some() {
            files += 1;
            if files > limits.max_files {
                return Err(InputError::TooManyFiles {
                    limit: limits.max_files,
                });
            }
            let Some(file) = receive_file(field).await? else {
                continue;
            };
            total += file.size();
            Node::File(file)
        } else {
            fields += 1;
            if fields > limits.max_fields {
                return Err(InputError::TooManyFields {
                    limit: limits.max_fields,
                });
            }
            let value = receive_text(field, limits.max_text - text, limits.max_text).await?;
            text += value.len();
            total += value.len() as u64;
            Node::Text(value)
        };
        group.insert(&segments, node);
    }
    Ok((group, total))
}

/// Reads a text field within the text budget left, decoding its charset.
async fn receive_text(mut field: Field<'_>, budget: usize, limit: usize) -> Result<String, InputError> {
    let encoding = field.encoding();
    let mut bytes = BytesMut::new();
    while let Some(chunk) = field.chunk().await? {
        if chunk.len() > budget - bytes.len() {
            return Err(InputError::TooMuchText { limit });
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(encoding.decode(&bytes).0.into_owned())
}

/// Streams a file field to a temporary file.
///
/// A part with no file name and no content is the browser reporting that no
/// file was chosen, so it's absent.
async fn receive_file(mut field: Field<'_>) -> Result<Option<UploadedFile>, InputError> {
    let client_name = field.file_name().unwrap_or_default().to_owned();
    let client_content_type = field.content_type().map(ToString::to_string);
    let mut destination: Option<(TempPath, karmaio::fs::File)> = None;
    let mut head = BytesMut::new();
    let mut size = 0;
    while let Some(chunk) = field.chunk().await? {
        if chunk.is_empty() {
            continue;
        }
        if destination.is_none() {
            destination = Some(create_temp().await.map_err(InputError::Upload)?);
        }
        let (_, file) = destination.as_mut().expect("created above");
        if head.len() < SNIFF_BYTES {
            let take = chunk.len().min(SNIFF_BYTES - head.len());
            head.extend_from_slice(&chunk[..take]);
        }
        let length = chunk.len() as u64;
        write_at(file, chunk, size).await?;
        size += length;
    }
    let path = match destination {
        Some((path, file)) => {
            file.close().await.map_err(InputError::Upload)?;
            path
        }
        None if client_name.is_empty() => return Ok(None),
        None => {
            let (path, file) = create_temp().await.map_err(InputError::Upload)?;
            file.close().await.map_err(InputError::Upload)?;
            path
        }
    };
    Ok(Some(UploadedFile(Rc::new(Upload {
        path,
        client_name,
        client_content_type,
        sniffed: infer::get(&head),
        size,
    }))))
}

async fn write_at(file: &mut karmaio::fs::File, chunk: Bytes, position: u64) -> Result<(), InputError> {
    file.write_all_at(chunk, position).await.0.map_err(InputError::Upload)
}
