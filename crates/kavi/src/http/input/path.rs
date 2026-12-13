//! The path of the value being decoded, kept as a chain of borrowed links.

use std::fmt::{self, Write};

/// Where a decoder is in the input: the root, or a field or list item of a parent.
///
/// Each nested decoder borrows its parent's link, so tracking costs nothing
/// until a path is rendered for a transform or an error.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Chain<'a> {
    /// The whole input.
    Root,
    /// A named field of the parent.
    Field { parent: &'a Chain<'a>, name: &'a str },
    /// A list item of the parent.
    Index { parent: &'a Chain<'a>, index: usize },
}

impl<'a> Chain<'a> {
    /// Links a named field below this one.
    #[inline]
    pub(crate) fn field<'b>(&'b self, name: &'b str) -> Chain<'b>
    where
        'a: 'b,
    {
        Chain::Field { parent: self, name }
    }

    /// Links a list item below this one.
    #[inline]
    pub(crate) fn index<'b>(&'b self, index: usize) -> Chain<'b>
    where
        'a: 'b,
    {
        Chain::Index { parent: self, index }
    }

    /// Renders the path in dotted form, such as `items.0.sku`, followed by `child` when given.
    pub(crate) fn render(&self, child: Option<&str>) -> String {
        let mut path = self.to_string();
        if let Some(child) = child {
            if !path.is_empty() {
                path.push('.');
            }
            path.push_str(child);
        }
        path
    }
}

impl Chain<'_> {
    /// Writes this path followed by a separator, or nothing at the root.
    fn prefix(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => Ok(()),
            _ => {
                fmt::Display::fmt(self, f)?;
                f.write_char('.')
            }
        }
    }
}

impl fmt::Display for Chain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => Ok(()),
            Self::Field { parent, name } => {
                parent.prefix(f)?;
                f.write_str(name)
            }
            Self::Index { parent, index } => {
                parent.prefix(f)?;
                write!(f, "{index}")
            }
        }
    }
}
