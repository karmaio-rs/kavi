//! Files compiled into the binary with [`crate::embed!`].

use std::{fmt, path::Path};

/// Files compiled into the binary with [`crate::embed!`], such as the views a
/// package ships.
///
/// A Rust binary is deployed without its dependencies' sources, so a package
/// embeds the files it reads at runtime. Each file is named by its path under
/// the embedded directory, with forward slashes, as in `mail/receipt.html`.
#[derive(Clone, Copy)]
pub struct Embedded {
    root: &'static str,
    files: &'static [(&'static str, &'static [u8])],
}

impl Embedded {
    #[doc(hidden)]
    #[must_use]
    pub const fn __new(root: &'static str, files: &'static [(&'static str, &'static [u8])]) -> Self {
        Self { root, files }
    }

    /// Returns the directory the files were embedded from, for messages.
    #[inline]
    #[must_use]
    pub fn root(&self) -> &'static Path {
        Path::new(self.root)
    }

    /// Returns the contents of the file at `name`, such as `mail/receipt.html`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&'static [u8]> {
        self.files
            .iter()
            .find_map(|(file, contents)| (*file == name).then_some(*contents))
    }

    /// Returns each file's name and contents, in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &'static [u8])> {
        self.files.iter().copied()
    }

    /// Returns how many files are embedded.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Returns whether no files are embedded.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

impl fmt::Debug for Embedded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Embedded")
            .field("root", &self.root)
            .field("files", &self.files.len())
            .finish()
    }
}
