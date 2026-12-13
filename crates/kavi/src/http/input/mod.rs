//! Typed request input: structs read from the query string and the body.
//!
//! Input is always read into a struct that derives [`Input`]:
//!
//! ```rust
//! use kavi::{Error, controller, http::{Request, RequestExt, input::Input}};
//!
//! #[derive(Input)]
//! struct NewPost {
//!     title: String,
//!     body: String,
//!     #[serde(default)]
//!     published: bool,
//! }
//!
//! #[controller]
//! async fn store(request: &mut Request) -> Result<String, Error> {
//!     let post: NewPost = request.parse().await?;
//!     Ok(post.title)
//! }
//! ```
//!
//! [`parse`](super::RequestExt::parse) reads a URL-encoded or multipart form,
//! or a JSON object, so one handler serves a browser form and a JSON client.
//! [`json`](super::RequestExt::json) reads JSON of any shape, such as a list,
//! and [`query`](super::RequestExt::query) reads the query string. The body
//! loads once, on the first read, and every later read shares it, so a
//! middleware and the controller can both read it.
//!
//! Forms carry only text, so form fields are parsed into their types: `"42"`
//! fills a `u32`, and `1`, `0`, `true`, `false`, `on`, `off`, `yes`, and `no`
//! fill a `bool`. A browser leaves an unchecked box out of the form, so a
//! `bool` field wants `#[serde(default)]`. Bracketed names nest:
//! `address[city]` fills a nested struct, and `items[0][sku]` or `tags[]` fill
//! a list, in index order. JSON keeps its own strict types.
//!
//! A field that doesn't fit its type fails with [`InvalidInput`], which names
//! the field by its dotted path, such as `items.0.sku`. Uploads arrive as
//! [`UploadedFile`] fields. The `input` config section, [`InputConfig`], limits
//! how many fields and files a form may send.

mod body;
mod config;
mod error;
mod form;
mod form_de;
mod json;
mod path;
mod transform;
mod upload;

use serde::de::DeserializeOwned;

pub use body::{BodyFormat, LoadedBody};
pub use config::InputConfig;
pub use error::{InputError, InvalidInput};
pub use kavi_macros::Input;
pub use upload::UploadedFile;

#[cfg(feature = "session")]
pub(crate) use body::loaded;
pub(crate) use body::{load, take};
pub(crate) use form::encode;
pub(crate) use transform::register as register_transform;

use crate::{Error, http::StatusCode};

/// A struct a request can be read into.
///
/// Derive it with `#[derive(Input)]`, which also writes the struct's
/// `Deserialize` implementation and accepts the same `#[serde(..)]`
/// attributes. Only structs with named fields derive it, so input always has a
/// declared shape: there's no reading arbitrary maps or loose values.
pub trait Input: DeserializeOwned {}

/// JSON a request body can be read into: an [`Input`] struct, or a list of them.
///
/// [`json`](super::RequestExt::json) accepts any of these, for APIs whose
/// body is a top-level list.
pub trait JsonInput: DeserializeOwned {}

impl<T: Input> JsonInput for T {}

impl<T: Input> JsonInput for Vec<T> {}

/// Decodes the query string into `T`, failing with a `400` when it doesn't fit.
pub(crate) fn decode_query<T: Input>(query: &str) -> Result<T, Error> {
    let config = InputConfig::current();
    let group = form::parse_urlencoded(query.as_bytes(), Some(config.max_fields)).map_err(InputError::from)?;
    form_de::decode(&group, &transform::Transforms::current())
        .map_err(|error| Error::with_status(StatusCode::BAD_REQUEST, error.into_invalid()))
}
