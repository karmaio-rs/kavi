//! Checking input against rules.
//!
//! Rules are declared on the fields of an [`Input`](crate::http::input::Input)
//! struct and checked when a request is read into it:
//!
//! ```rust
//! use kavi::http::input::Input;
//!
//! #[derive(Input)]
//! struct Register {
//!     #[validate(min_length(3), max_length(40), alpha_dash)]
//!     username: String,
//!     #[validate(email, label = "email address")]
//!     email: String,
//!     #[validate(min_length(12), confirmed)]
//!     password: String,
//!     password_confirmation: String,
//!     #[validate(min(13).message("You must be at least 13 to register."))]
//!     age: u8,
//! }
//! ```
//!
//! Each rule is typed: `min_length` checks text, `min` checks numbers, and a
//! rule on a field of the wrong type doesn't compile. Whether a field is
//! required comes from its type: a `String` field is required, an
//! `Option<String>` field isn't, and a
//! [`Sometimes`] field may be left out
//! entirely. The rules of an optional field run only when it has a value.
//!
//! The built-in rules are in [`rules`]. Any value implementing [`Rule`] is a
//! rule too, including a function or closure taking the field's value and
//! returning `Result<(), Message>`.
//!
//! A field's value can be changed before its rules run, with
//! `#[transform(trim, lowercase)]`; see [`transforms`].
//!
//! Reading collects every failure, and [`InvalidInput`] lists them by field.
//! An API client gets them as a `422` JSON body. A browser that submitted a
//! form is redirected back to it, with the errors and its input flashed to
//! the session; see [`respond`].

#[cfg(feature = "session")]
mod errors;
pub(crate) mod message;
mod respond;
pub mod rules;
pub mod transforms;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    hash::BuildHasher,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::{
        NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64,
        NonZeroU128,
    },
};

#[cfg(feature = "session")]
pub use errors::Errors;
#[cfg(feature = "session")]
pub(crate) use errors::FlashedErrors;
pub use message::Message;
#[cfg(feature = "session")]
pub(crate) use respond::ERRORS;
pub(crate) use respond::record_form;
pub use respond::respond;

pub use crate::http::input::InvalidInput;
use crate::http::input::{Sometimes, UploadedFile};

/// A check of one value.
///
/// Implement it for a type to use the type as a rule in `#[validate(..)]`.
/// `T` is the value the rule checks: `str` for text fields, `[T]` for lists,
/// and the type itself otherwise. Functions and closures taking `&T` and
/// returning `Result<(), Message>` are rules too.
///
/// ```rust
/// use kavi::validation::{Message, Rule};
///
/// struct Even;
///
/// impl Rule<u32> for Even {
///     fn check(&self, value: &u32) -> Result<(), Message> {
///         if value % 2 == 0 {
///             Ok(())
///         } else {
///             Err(Message::new("The :attribute field must be even."))
///         }
///     }
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't check a value of type `{T}`",
    label = "this rule doesn't apply to `{T}`",
    note = "text rules check `String` fields, number rules check numbers, and list rules check `Vec` fields; use `each(..)` to check a list's items"
)]
pub trait Rule<T: ?Sized> {
    /// Checks the value, returning the message to show when it fails.
    ///
    /// # Errors
    /// Returns the failure's message, whose placeholders such as `:attribute`
    /// are filled in when it's recorded.
    fn check(&self, value: &T) -> Result<(), Message>;
}

impl<T: ?Sized, F: Fn(&T) -> Result<(), Message>> Rule<T> for F {
    #[inline]
    fn check(&self, value: &T) -> Result<(), Message> {
        self(value)
    }
}

/// Checks `value` against `rule`.
#[doc(hidden)]
#[inline]
pub fn apply<T: ?Sized, R: Rule<T>>(rule: &R, value: &T) -> Result<(), Message> {
    rule.check(value)
}

/// Whether a field holds a value, as presence rules see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// The field has no value: it was left out, `null`, or blank.
    Absent,
    /// The field was sent with an empty value, such as `null` for a
    /// `Sometimes<Option<T>>` field, empty text, or an empty list.
    Empty,
    /// The field has a value.
    Filled,
    /// A [`Sometimes`] field the request left out. Its rules don't run.
    Skipped,
}

/// A field type rules can check.
///
/// It gives the value rules see, unwrapping `Option`, [`Sometimes`], and
/// `Box`, and viewing `String` as `str` and `Vec<T>` as `[T]`.
#[diagnostic::on_unimplemented(
    message = "rules can't check a field of type `{Self}`",
    note = "derive `InputField` for the type, or implement `Checked` for it"
)]
pub trait Checked {
    /// The value rules check.
    type Value: ?Sized;

    /// Returns the value rules check, or `None` when there is none.
    fn value(&self) -> Option<&Self::Value>;

    /// Returns whether the field holds a value.
    #[inline]
    fn presence(&self) -> Presence {
        if self.value().is_some() {
            Presence::Filled
        } else {
            Presence::Absent
        }
    }
}

macro_rules! checked_self {
    ($($ty:ty),* $(,)?) => {$(
        impl Checked for $ty {
            type Value = Self;

            #[inline]
            fn value(&self) -> Option<&Self> {
                Some(self)
            }
        }

        transforms::transformable_self!($ty);
    )*};
}

checked_self! {
    bool, char,
    i8, i16, i32, i64, i128, isize,
    u8, u16, u32, u64, u128, usize,
    f32, f64,
    NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128,
    NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64, NonZeroU128,
    IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr,
    UploadedFile,
    jiff::civil::Date, jiff::civil::Time, jiff::civil::DateTime,
    jiff::Timestamp, jiff::ZonedDateTime, jiff::Span, jiff::SignedDuration,
}

#[cfg(feature = "uuid")]
checked_self!(uuid::Uuid);

impl Checked for String {
    type Value = str;

    #[inline]
    fn value(&self) -> Option<&str> {
        Some(self)
    }

    #[inline]
    fn presence(&self) -> Presence {
        if self.is_empty() {
            Presence::Empty
        } else {
            Presence::Filled
        }
    }
}

impl<T> Checked for Vec<T> {
    type Value = [T];

    #[inline]
    fn value(&self) -> Option<&[T]> {
        Some(self)
    }

    #[inline]
    fn presence(&self) -> Presence {
        if self.is_empty() {
            Presence::Empty
        } else {
            Presence::Filled
        }
    }
}

macro_rules! checked_collection {
    ($($ty:ty => [$($generics:tt)*]),* $(,)?) => {$(
        impl<$($generics)*> Checked for $ty {
            type Value = Self;

            #[inline]
            fn value(&self) -> Option<&Self> {
                Some(self)
            }

            #[inline]
            fn presence(&self) -> Presence {
                if self.is_empty() {
                    Presence::Empty
                } else {
                    Presence::Filled
                }
            }
        }
    )*};
}

checked_collection! {
    HashMap<String, T, S> => [T, S: BuildHasher],
    BTreeMap<String, T> => [T],
    HashSet<T, S> => [T, S: BuildHasher],
    BTreeSet<T> => [T],
}

impl<T: Checked> Checked for Option<T> {
    type Value = T::Value;

    #[inline]
    fn value(&self) -> Option<&T::Value> {
        self.as_ref().and_then(T::value)
    }

    #[inline]
    fn presence(&self) -> Presence {
        self.as_ref().map_or(Presence::Absent, T::presence)
    }
}

impl<T: Checked> Checked for Sometimes<T> {
    type Value = T::Value;

    #[inline]
    fn value(&self) -> Option<&T::Value> {
        self.as_present().and_then(T::value)
    }

    #[inline]
    fn presence(&self) -> Presence {
        match self {
            Self::Missing => Presence::Skipped,
            // A sent field is there, even when it's empty.
            Self::Present(value) => match value.presence() {
                Presence::Absent => Presence::Empty,
                presence => presence,
            },
        }
    }
}

impl<T: Checked + ?Sized> Checked for Box<T> {
    type Value = T::Value;

    #[inline]
    fn value(&self) -> Option<&T::Value> {
        (**self).value()
    }

    #[inline]
    fn presence(&self) -> Presence {
        (**self).presence()
    }
}

/// The items of a list or map, for `each(..)`.
#[doc(hidden)]
pub trait Items {
    /// The item type.
    type Item;

    /// Returns each item with its key in the path and its position in a list.
    fn items(&self) -> Vec<(String, Option<usize>, &Self::Item)>;
}

impl<T> Items for [T] {
    type Item = T;

    fn items(&self) -> Vec<(String, Option<usize>, &T)> {
        self.iter()
            .enumerate()
            .map(|(index, item)| (index.to_string(), Some(index), item))
            .collect()
    }
}

impl<T, S> Items for HashMap<String, T, S> {
    type Item = T;

    fn items(&self) -> Vec<(String, Option<usize>, &T)> {
        self.iter().map(|(key, value)| (key.clone(), None, value)).collect()
    }
}

impl<T> Items for BTreeMap<String, T> {
    type Item = T;

    fn items(&self) -> Vec<(String, Option<usize>, &T)> {
        self.iter().map(|(key, value)| (key.clone(), None, value)).collect()
    }
}

/// Presence rules, which check whether a field holds a value.
#[doc(hidden)]
pub mod presence {
    use super::{Checked, Message, Presence};

    /// The value a field must have for `accepted` and `declined`.
    pub trait Answer {
        /// Returns `Some(true)` for yes, `Some(false)` for no, and `None` otherwise.
        fn answer(&self) -> Option<bool>;
    }

    impl Answer for bool {
        #[inline]
        fn answer(&self) -> Option<bool> {
            Some(*self)
        }
    }

    impl Answer for str {
        fn answer(&self) -> Option<bool> {
            match self {
                "yes" | "on" | "1" | "true" => Some(true),
                "no" | "off" | "0" | "false" => Some(false),
                _ => None,
            }
        }
    }

    macro_rules! integer_answers {
        ($($ty:ty),*) => {$(
            impl Answer for $ty {
                #[inline]
                fn answer(&self) -> Option<bool> {
                    match *self {
                        1 => Some(true),
                        0 => Some(false),
                        _ => None,
                    }
                }
            }
        )*};
    }

    integer_answers!(i8, i16, i32, i64, u8, u16, u32, u64);

    fn missing<T: Checked + ?Sized>(value: &T) -> bool {
        matches!(value.presence(), Presence::Absent | Presence::Empty | Presence::Skipped)
    }

    /// A field that's sent must not be empty.
    pub fn filled<T: Checked + ?Sized>(value: &T) -> Result<(), Message> {
        if value.presence() == Presence::Empty {
            return Err(Message::new("The :attribute field must have a value."));
        }
        Ok(())
    }

    /// The field must be left out or empty.
    pub fn prohibited<T: Checked + ?Sized>(value: &T) -> Result<(), Message> {
        if missing(value) {
            Ok(())
        } else {
            Err(Message::new("The :attribute field is prohibited."))
        }
    }

    /// The field must be "yes", "on", 1, "1", true, or "true".
    pub fn accepted<T: Checked + ?Sized>(value: &T) -> Result<(), Message>
    where
        T::Value: Answer,
    {
        if value.value().and_then(Answer::answer) == Some(true) {
            Ok(())
        } else {
            Err(Message::new("The :attribute field must be accepted."))
        }
    }

    /// The field must be "no", "off", 0, "0", false, or "false".
    pub fn declined<T: Checked + ?Sized>(value: &T) -> Result<(), Message>
    where
        T::Value: Answer,
    {
        if value.value().and_then(Answer::answer) == Some(false) {
            Ok(())
        } else {
            Err(Message::new("The :attribute field must be declined."))
        }
    }

    /// The field must have a value, when its condition holds.
    pub fn required_if<T: Checked + ?Sized>(value: &T) -> Result<(), Message> {
        if missing(value) {
            Err(Message::new("The :attribute field is required."))
        } else {
            Ok(())
        }
    }

    /// The field must be left out or empty, when its condition holds.
    pub fn prohibited_if<T: Checked + ?Sized>(value: &T) -> Result<(), Message> {
        prohibited(value)
    }

    /// The field must be accepted, when its condition holds.
    pub fn accepted_if<T: Checked + ?Sized>(value: &T) -> Result<(), Message>
    where
        T::Value: Answer,
    {
        accepted(value)
    }
}
