//! Field errors flashed by a failed form submission.

use serde::{Deserialize, Serialize};

use crate::http::input::InvalidInput;

/// The errors a failed submission flashes, with the form they belong to.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct FlashedErrors {
    pub(crate) form: Option<String>,
    pub(crate) errors: InvalidInput,
}

/// The field errors of one form, flashed by its last failed submission.
///
/// [`Session::errors`](crate::http::session::Session::errors) returns it. It's empty when
/// the last request didn't fail validation, or failed for another form.
#[derive(Clone, Debug, Default)]
pub struct Errors {
    flashed: Option<FlashedErrors>,
    form: Option<String>,
}

impl Errors {
    pub(crate) fn new(flashed: Option<FlashedErrors>, form: Option<String>) -> Self {
        Self { flashed, form }
    }

    /// Returns the errors of the form named `form`, from `#[input(form = "..")]`.
    #[must_use]
    pub fn form(&self, form: &str) -> Self {
        Self {
            flashed: self.flashed.clone(),
            form: Some(form.to_owned()),
        }
    }

    fn errors(&self) -> Option<&InvalidInput> {
        let flashed = self.flashed.as_ref()?;
        (flashed.form == self.form).then_some(&flashed.errors)
    }

    /// Returns whether the form has no errors.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.errors().is_none_or(InvalidInput::is_empty)
    }

    /// Returns whether the field at `path`, such as `email` or `items.0.sku`, has errors.
    #[inline]
    pub fn has(&self, path: &str) -> bool {
        !self.get(path).is_empty()
    }

    /// Returns the field's first message.
    #[inline]
    pub fn first(&self, path: &str) -> Option<&str> {
        self.get(path).first().map(String::as_str)
    }

    /// Returns the field's messages.
    pub fn get(&self, path: &str) -> &[String] {
        self.errors().map_or(&[], |errors| errors.messages(path))
    }

    /// Returns each field with errors and its messages, in the order they were found.
    pub fn fields(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.errors().into_iter().flat_map(InvalidInput::fields)
    }

    /// Returns every message, in the order they were found.
    pub fn all(&self) -> impl Iterator<Item = &str> {
        self.fields()
            .flat_map(|(_, messages)| messages.iter().map(String::as_str))
    }
}
