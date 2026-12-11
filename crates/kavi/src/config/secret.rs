use std::fmt;

/// A configuration value that must never appear in logs.
///
/// `Debug` prints `Secret([redacted])`, and there is no `Display`, so a secret
/// can't leak through formatting by accident. Read it explicitly with
/// [`Self::expose`]. A secret field loads from the environment exactly like
/// the value it wraps.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret<T>(T);

impl<T> Secret<T> {
    /// Wraps a value.
    #[inline]
    pub const fn new(value: T) -> Self {
        Self(value)
    }

    /// Returns the secret value.
    #[inline]
    pub fn expose(&self) -> &T {
        &self.0
    }

    /// Returns the secret value, consuming the wrapper.
    #[inline]
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> From<T> for Secret<T> {
    #[inline]
    fn from(value: T) -> Self {
        Self(value)
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret([redacted])")
    }
}
