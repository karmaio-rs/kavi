//! Changing a field's value after it decodes, before its rules run.
//!
//! Transforms are declared with `#[transform(..)]` on the fields of an
//! [`Input`](crate::http::input::Input) struct and applied left to right:
//!
//! ```rust
//! use kavi::http::input::Input;
//!
//! fn strip_dashes(value: &mut String) {
//!     value.retain(|c| c != '-');
//! }
//!
//! #[derive(Input)]
//! struct Subscribe {
//!     #[transform(trim, lowercase)]
//!     #[validate(email)]
//!     email: String,
//!     #[transform(strip_dashes)]
//!     #[validate(digits(16))]
//!     card_reference: String,
//!     #[transform(squish)]
//!     tags: Vec<String>,
//! }
//! ```
//!
//! A transform runs only on a value the request sent, after the
//! input-wide transforms such as
//! [`trim_strings`](crate::http::middleware::trim_strings), and before any
//! of the struct's rules or its `check` hook. It doesn't run on a value a
//! default fills in. It reaches through `Option`,
//! [`Sometimes`], `Box`, lists, sets, and the
//! values of maps. Old input flashed back to a form keeps the text the
//! client sent.
//!
//! A field with `confirmed` and transforms needs the same transforms on its
//! `_confirmation` field, so both sides are compared after the same changes.
//!
//! The built-in transforms change `String` values. Any value implementing
//! [`Transform`] is a transform too, including a function taking `&mut` the
//! field's value.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::{BuildHasher, Hash},
};

use crate::http::input::Sometimes;

/// A change to a field's value, declared with `#[transform(..)]`.
///
/// Implemented for every function and closure taking `&mut T`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't transform a value of type `{T}`",
    label = "this transform doesn't apply to `{T}`",
    note = "the built-in transforms change `String` values; for another type, write a function taking `&mut` a value of that type"
)]
pub trait Transform<T: ?Sized> {
    /// Changes the value in place.
    fn transform(&self, value: &mut T);
}

impl<T: ?Sized, F: Fn(&mut T)> Transform<T> for F {
    #[inline]
    fn transform(&self, value: &mut T) {
        self(value);
    }
}

/// A field type transforms can change.
///
/// It gives the value a transform changes: `String` itself, the item of a
/// list or set, the value of a map, and the value inside `Option`,
/// [`Sometimes`], and `Box`. A type deriving `InputField` is changed as a
/// whole, so a transform for one is a function taking `&mut` that type.
#[diagnostic::on_unimplemented(
    message = "transforms can't change a field of type `{Self}`",
    note = "derive `InputField` for the type, or implement `Transformable` for it"
)]
pub trait Transformable {
    /// The value a transform changes.
    type Value: ?Sized;

    /// Applies `transform` to every value this holds.
    fn transform_with<X: Transform<Self::Value> + ?Sized>(&mut self, transform: &X);
}

/// Implements [`Transformable`] for types a transform changes as a whole.
macro_rules! transformable_self {
    ($($ty:ty),* $(,)?) => {$(
        impl $crate::validation::transforms::Transformable for $ty {
            type Value = Self;

            #[inline]
            fn transform_with<X: $crate::validation::transforms::Transform<Self> + ?Sized>(&mut self, transform: &X) {
                transform.transform(self);
            }
        }
    )*};
}

pub(crate) use transformable_self;

transformable_self!(String);

impl<T: Transformable> Transformable for Option<T> {
    type Value = T::Value;

    #[inline]
    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        if let Some(value) = self {
            value.transform_with(transform);
        }
    }
}

impl<T: Transformable> Transformable for Sometimes<T> {
    type Value = T::Value;

    #[inline]
    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        if let Self::Present(value) = self {
            value.transform_with(transform);
        }
    }
}

impl<T: Transformable + ?Sized> Transformable for Box<T> {
    type Value = T::Value;

    #[inline]
    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        (**self).transform_with(transform);
    }
}

impl<T: Transformable> Transformable for Vec<T> {
    type Value = T::Value;

    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        for item in self {
            item.transform_with(transform);
        }
    }
}

impl<T: Transformable + Eq + Hash, S: BuildHasher + Default> Transformable for HashSet<T, S> {
    type Value = T::Value;

    /// Rebuilds the set, so items a transform makes equal become one.
    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        *self = std::mem::take(self)
            .into_iter()
            .map(|mut item| {
                item.transform_with(transform);
                item
            })
            .collect();
    }
}

impl<T: Transformable + Ord> Transformable for BTreeSet<T> {
    type Value = T::Value;

    /// Rebuilds the set, so items a transform makes equal become one.
    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        *self = std::mem::take(self)
            .into_iter()
            .map(|mut item| {
                item.transform_with(transform);
                item
            })
            .collect();
    }
}

impl<K, T: Transformable, S> Transformable for HashMap<K, T, S> {
    type Value = T::Value;

    /// Changes the values, leaving the keys as they are.
    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        for value in self.values_mut() {
            value.transform_with(transform);
        }
    }
}

impl<K, T: Transformable> Transformable for BTreeMap<K, T> {
    type Value = T::Value;

    /// Changes the values, leaving the keys as they are.
    fn transform_with<X: Transform<T::Value> + ?Sized>(&mut self, transform: &X) {
        for value in self.values_mut() {
            value.transform_with(transform);
        }
    }
}

/// Applies `transform` to `value`.
#[doc(hidden)]
#[inline]
pub fn apply<T: Transformable + ?Sized, X: Transform<T::Value>>(value: &mut T, transform: &X) {
    value.transform_with(transform);
}

/// Lowercases text. Returned by [`lowercase`].
#[derive(Clone, Copy, Debug)]
pub struct Lowercase;

/// Lowercases text, with Unicode's rules: `Ünïcode` becomes `ünïcode`.
#[must_use]
pub const fn lowercase() -> Lowercase {
    Lowercase
}

impl Transform<String> for Lowercase {
    fn transform(&self, value: &mut String) {
        *value = value.to_lowercase();
    }
}

/// Uppercases text. Returned by [`uppercase`].
#[derive(Clone, Copy, Debug)]
pub struct Uppercase;

/// Uppercases text, with Unicode's rules: `straße` becomes `STRASSE`.
#[must_use]
pub const fn uppercase() -> Uppercase {
    Uppercase
}

impl Transform<String> for Uppercase {
    fn transform(&self, value: &mut String) {
        *value = value.to_uppercase();
    }
}

/// Trims whitespace from both ends of text. Returned by [`trim`].
#[derive(Clone, Copy, Debug)]
pub struct Trim;

/// Trims whitespace from both ends of text.
#[must_use]
pub const fn trim() -> Trim {
    Trim
}

impl Transform<String> for Trim {
    fn transform(&self, value: &mut String) {
        let end = value.trim_end().len();
        value.truncate(end);
        let start = value.len() - value.trim_start().len();
        value.drain(..start);
    }
}

/// Trims text and collapses each run of whitespace inside it to one space.
/// Returned by [`squish`].
#[derive(Clone, Copy, Debug)]
pub struct Squish;

/// Trims text and collapses each run of whitespace inside it to one space:
/// `"  two \n words "` becomes `"two words"`.
#[must_use]
pub const fn squish() -> Squish {
    Squish
}

impl Transform<String> for Squish {
    fn transform(&self, value: &mut String) {
        let mut squished = String::with_capacity(value.len());
        for word in value.split_whitespace() {
            if !squished.is_empty() {
                squished.push(' ');
            }
            squished.push_str(word);
        }
        *value = squished;
    }
}
