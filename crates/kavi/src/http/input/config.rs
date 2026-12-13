//! The `input` config section: how many fields and files a form may send.

use crate::config::Section;

/// Limits on the forms a request body may carry, beyond its byte ceiling.
///
/// Every application loads it; there is nothing to declare. The body's total
/// size is set by [`body_limit`](crate::http::middleware::body_limit), 2 MiB
/// without it. Going over any of these limits responds with a
/// `413 Content Too Large`.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | [`max_fields`](Self::max_fields) | `INPUT_MAX_FIELDS` | `1000` |
/// | [`max_files`](Self::max_files) | `INPUT_MAX_FILES` | `20` |
/// | [`max_text`](Self::max_text) | `INPUT_MAX_TEXT` | `2097152` (2 MiB) |
#[derive(Clone, Debug, Section)]
#[section(crate = "crate")]
#[non_exhaustive]
pub struct InputConfig {
    /// The most text fields a URL-encoded or multipart form may send.
    #[env("INPUT_MAX_FIELDS", default = "1000")]
    pub max_fields: usize,
    /// The most files a multipart form may upload.
    #[env("INPUT_MAX_FILES", default = "20")]
    pub max_files: usize,
    /// The most bytes a multipart form's text fields may hold together.
    #[env("INPUT_MAX_TEXT", default = "2097152")]
    pub max_text: usize,
}

impl InputConfig {
    /// Returns the application's limits, or the defaults outside an application.
    pub(crate) fn current() -> Self {
        crate::config::<Self>().map_or_else(|_| Self::default(), |config| Self::clone(&config))
    }
}

impl Default for InputConfig {
    #[inline]
    fn default() -> Self {
        Self {
            max_fields: 1000,
            max_files: 20,
            max_text: 2 * 1024 * 1024,
        }
    }
}
