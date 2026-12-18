//! Finding a view's file from its name.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::support::embed::Embedded;

/// Where a namespace's views live: a directory, or files compiled into the
/// binary with [`crate::embed!`], as a package's views are.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ViewSource {
    /// A directory. A relative one resolves against the application's base path.
    Directory(PathBuf),
    /// Files embedded in the binary.
    Embedded(Embedded),
}

impl From<Embedded> for ViewSource {
    #[inline]
    fn from(files: Embedded) -> Self {
        Self::Embedded(files)
    }
}

impl From<PathBuf> for ViewSource {
    #[inline]
    fn from(directory: PathBuf) -> Self {
        Self::Directory(directory)
    }
}

impl From<&Path> for ViewSource {
    #[inline]
    fn from(directory: &Path) -> Self {
        Self::Directory(directory.to_owned())
    }
}

impl From<&str> for ViewSource {
    #[inline]
    fn from(directory: &str) -> Self {
        Self::Directory(directory.into())
    }
}

impl From<String> for ViewSource {
    #[inline]
    fn from(directory: String) -> Self {
        Self::Directory(directory.into())
    }
}

/// Why a view's file can't be found.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ViewError {
    /// No file has the view's name.
    #[error("the view `{name}` doesn't exist: there's no {}", list(.tried))]
    NotFound {
        /// The view's name.
        name: String,
        /// The files looked for, in order.
        tried: Vec<PathBuf>,
    },
    /// The name's namespace isn't registered.
    #[error(
        "the view `{name}` is in the namespace `{namespace}`, which isn't registered; register it with `views.namespace(\"{namespace}\", ..)`"
    )]
    UnknownNamespace {
        /// The view's name.
        name: String,
        /// The namespace before `::`.
        namespace: String,
    },
    /// The name isn't a valid view name.
    #[error("`{name}` isn't a view name: name views with dots for directories, as in `users.index`")]
    InvalidName {
        /// The name given.
        name: String,
    },
}

fn list(tried: &[PathBuf]) -> String {
    let files: Vec<String> = tried.iter().map(|path| format!("`{}`", path.display())).collect();
    match files.as_slice() {
        [] => "file".to_owned(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
    }
}

/// A view's file, on disk or embedded in the binary.
#[derive(Clone, Debug)]
pub(crate) struct ViewFile {
    /// The file, or the path it was embedded from, for messages.
    pub(crate) path: PathBuf,
    embedded: Option<&'static [u8]>,
}

impl ViewFile {
    /// Reads the file's contents.
    pub(crate) fn contents(&self) -> io::Result<Cow<'static, str>> {
        match self.embedded {
            Some(bytes) => std::str::from_utf8(bytes)
                .map(Cow::Borrowed)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            None => std::fs::read_to_string(&self.path).map(Cow::Owned),
        }
    }

    /// Returns what changes when a file on disk is edited, or `None` for an
    /// embedded file, which never changes.
    pub(crate) fn stamp(&self) -> Option<Stamp> {
        self.embedded.is_none().then(|| stamp(&self.path)).flatten()
    }
}

/// A file's modification time and size, compared to notice an edit.
pub(crate) type Stamp = (SystemTime, u64);

pub(crate) fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

/// Finds views by name in the application's directory and in namespaces.
///
/// `users.index` is `users/index.html` in the application's views, and a
/// name ending in `.html` is a path as written. `billing::invoice` is
/// `invoice.html` in the `billing` namespace, which the application
/// overrides with `vendor/billing/invoice.html` in its own views.
pub(crate) struct Finder {
    directory: PathBuf,
    namespaces: BTreeMap<String, ViewSource>,
}

impl Finder {
    pub(crate) fn new(directory: PathBuf, namespaces: BTreeMap<String, ViewSource>) -> Self {
        Self { directory, namespaces }
    }

    /// Finds the file for the view `name`.
    pub(crate) fn find(&self, name: &str) -> Result<ViewFile, ViewError> {
        let invalid = || ViewError::InvalidName { name: name.to_owned() };
        let (namespace, view) = match name.split_once("::") {
            Some((namespace, view)) => (Some(namespace), view),
            None => (None, name),
        };
        let relative = relative_path(view).ok_or_else(invalid)?;
        let mut tried = Vec::new();
        let Some(namespace) = namespace else {
            return on_disk(&self.directory.join(&relative), &mut tried).ok_or_else(|| ViewError::NotFound {
                name: name.to_owned(),
                tried,
            });
        };
        let source = self
            .namespaces
            .get(namespace)
            .ok_or_else(|| ViewError::UnknownNamespace {
                name: name.to_owned(),
                namespace: namespace.to_owned(),
            })?;
        let vendor = self.directory.join("vendor").join(namespace).join(&relative);
        if let Some(file) = on_disk(&vendor, &mut tried) {
            return Ok(file);
        }
        let found = match source {
            ViewSource::Directory(directory) => on_disk(&directory.join(&relative), &mut tried),
            ViewSource::Embedded(files) => {
                let path = files.root().join(&relative);
                let key = relative.to_string_lossy().replace('\\', "/");
                match files.get(&key) {
                    Some(bytes) => Some(ViewFile {
                        path,
                        embedded: Some(bytes),
                    }),
                    None => {
                        tried.push(path);
                        None
                    }
                }
            }
        };
        found.ok_or_else(|| ViewError::NotFound {
            name: name.to_owned(),
            tried,
        })
    }
}

fn on_disk(path: &Path, tried: &mut Vec<PathBuf>) -> Option<ViewFile> {
    if path.is_file() {
        Some(ViewFile {
            path: path.to_owned(),
            embedded: None,
        })
    } else {
        tried.push(path.to_owned());
        None
    }
}

/// Turns a view name into a relative path: `users.index` is
/// `users/index.html`, and `users/index.html` stays as written. A name that
/// would leave the views directory is refused.
fn relative_path(name: &str) -> Option<PathBuf> {
    let path = match name.strip_suffix(".html") {
        Some(stem) if !stem.is_empty() => format!("{stem}.html"),
        _ => format!("{}.html", name.replace('.', "/")),
    };
    let mut relative = PathBuf::new();
    for segment in path.split('/') {
        // `:` would let a segment such as `C:` name a drive on Windows.
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains(['\\', ':']) {
            return None;
        }
        relative.push(segment);
    }
    Some(relative)
}

impl fmt::Debug for Finder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Finder")
            .field("directory", &self.directory)
            .field("namespaces", &self.namespaces.keys().collect::<Vec<_>>())
            .finish()
    }
}
