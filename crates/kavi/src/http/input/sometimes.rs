//! Fields a request may leave out.

/// A field a request may leave out, told apart from one it sent.
///
/// An `Option` field can't tell a field the request left out from one it
/// sent empty. A `PATCH` request often sends only the fields that changed, so
/// a missing field means "keep the current value" and `null` means "clear
/// it". Declare those fields as `Sometimes<T>`:
///
/// ```rust
/// use kavi::http::input::{Input, Sometimes};
///
/// #[derive(Input)]
/// struct EditProfile {
///     name: Sometimes<String>,
///     bio: Sometimes<Option<String>>,
/// }
/// ```
///
/// A field the request leaves out is [`Sometimes::Missing`], and none of its
/// rules run, conditional ones such as `required_if` included: the field
/// is checked only when it's sent. A field it sends is [`Sometimes::Present`], and must fit `T`:
/// a sent `Sometimes<String>` must be text, so to let a sent field be empty,
/// declare it `Sometimes<Option<T>>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Sometimes<T> {
    /// The request left the field out.
    #[default]
    Missing,
    /// The request sent the field.
    Present(T),
}

impl<T> Sometimes<T> {
    /// Returns the sent value, or `None` when the request left the field out.
    #[inline]
    pub fn present(self) -> Option<T> {
        match self {
            Self::Missing => None,
            Self::Present(value) => Some(value),
        }
    }

    /// Returns a reference to the sent value.
    #[inline]
    pub fn as_present(&self) -> Option<&T> {
        match self {
            Self::Missing => None,
            Self::Present(value) => Some(value),
        }
    }

    /// Returns whether the request left the field out.
    #[inline]
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }

    /// Returns whether the request sent the field.
    #[inline]
    pub fn is_present(&self) -> bool {
        matches!(self, Self::Present(_))
    }
}

impl<T> Sometimes<Option<T>> {
    /// Returns whether the request sent the field empty, as `null` or blank text.
    #[inline]
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Present(None))
    }
}

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Sometimes<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::Present)
    }
}
