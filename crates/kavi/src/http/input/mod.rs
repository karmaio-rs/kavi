//! Typed request input: structs read from the query string and the body.
//!
//! Input is always read into a struct that derives [`Input`]:
//!
//! ```rust
//! use kavi::{Error, dispatch::controller, http::{Request, RequestExt, input::Input}};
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
//! Reading checks every field and fails with [`InvalidInput`] listing all the
//! problems at once, each under its field's dotted path, such as
//! `items.0.sku`: values that don't fit their types, required fields left
//! out, and the rules declared with `#[validate(..)]`, described in
//! [`validation`](crate::validation). A field's type says whether it's
//! required: `T` must be sent, `Option<T>` may be left out or empty, and
//! [`Sometimes<T>`] tells a field left out from one sent empty, for partial
//! updates. Enums and one-field structs derive [`InputField`] to be fields.
//!
//! Uploads arrive as [`UploadedFile`] fields. The `input` config section,
//! [`InputConfig`], limits how many fields and files a form may send.

mod body;
mod config;
#[doc(hidden)]
pub mod decode;
mod error;
mod form;
mod form_de;
mod json;
mod path;
mod sometimes;
mod transform;
mod upload;

use serde::de::DeserializeOwned;

use decode::Decode;

pub use body::{BodyFormat, LoadedBody};
pub use config::InputConfig;
pub use error::{InputError, InvalidInput};
pub use kavi_macros::{Input, InputField};
pub use sometimes::Sometimes;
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
/// `Deserialize` implementation and accepts the `#[serde(..)]` attributes
/// that name and default fields. Only structs with named fields derive it, so
/// input always has a declared shape: there's no reading arbitrary maps or
/// loose values.
///
/// Reading a request into an `Input` struct collects every problem at once:
/// each field that doesn't fit its type, and each rule it fails, so a form
/// shows the user everything that needs fixing.
pub trait Input: Decode + DeserializeOwned {
    /// The form the struct's errors are flashed under, from `#[input(form = "..")]`.
    ///
    /// A page with two forms names them, so each shows only its own errors.
    const FORM: Option<&'static str> = None;

    /// Runs the struct's rules on a value built in code, such as a row imported from a file.
    ///
    /// The async `check` hook doesn't run, because it reads the request.
    ///
    /// # Errors
    /// Returns every rule the value fails.
    fn validate(&self) -> Result<(), InvalidInput> {
        let mut errors = InvalidInput::new();
        self.revalidate(&mut decode::Finish::root(&mut errors));
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

/// JSON a request body can be read into: an [`Input`] struct, or a list of them.
///
/// [`json`](super::RequestExt::json) accepts any of these, for APIs whose
/// body is a top-level list.
pub trait JsonInput: Decode {}

impl<T: Input> JsonInput for T {}

impl<T: Input> JsonInput for Vec<T> {}

/// Decodes the query string into `T`, failing with a `400` when it doesn't fit.
pub(crate) fn decode_query<T: Input>(query: &str) -> Result<T, Error> {
    let config = InputConfig::current();
    let group = form::parse_urlencoded(query.as_bytes(), Some(config.max_fields)).map_err(InputError::from)?;
    form_de::decode(&group, &transform::Transforms::current())
        .map_err(|errors| Error::with_status(StatusCode::BAD_REQUEST, errors))
}

/// Runs `value`'s `check` hooks, failing with `status` when one reports field errors.
pub(crate) async fn checked<T: Decode>(
    value: T,
    request: &crate::http::Request,
    status: StatusCode,
) -> Result<T, Error> {
    if T::CHECKS {
        value
            .check(request, "")
            .await
            .map_err(|error| restatus(error, status))?;
    }
    Ok(value)
}

/// Gives field errors a hook returned the status of the read that ran it.
fn restatus(error: Error, status: StatusCode) -> Error {
    if status == StatusCode::UNPROCESSABLE_ENTITY {
        return error;
    }
    match error.downcast_ref::<InvalidInput>() {
        Some(errors) => Error::with_status(status, errors.clone()),
        None => error,
    }
}
