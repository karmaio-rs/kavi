//! A view's data, serialized into template values as it is added.

use std::{collections::BTreeMap, sync::Arc};

use minijinja::value::{Serde, Value, ValueKind};
use serde::{Serialize, Serializer};

use crate::Error;

/// A view's data: names and the template values they display.
///
/// Each value is serialized when it is added, so a struct the view holds is
/// never borrowed again. A value that can't be serialized is held as a
/// failure, and rendering the view reports it as a `500`.
///
/// Build it with [`data!`](super::data), or from any `Serialize` value that
/// serializes to a map, such as a struct. [`Html`](crate::http::Html) values
/// stay trusted, and [`minijinja::Value`]s keep their objects and methods.
#[derive(Clone, Debug, Default)]
pub struct ViewData {
    values: BTreeMap<String, Value>,
    failure: Option<Arc<str>>,
}

impl ViewData {
    /// Creates empty view data.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a value under `name`, replacing any value with the same name.
    pub fn insert(&mut self, name: impl Into<String>, value: impl Serialize) {
        let name = name.into();
        match to_value(&value) {
            Ok(value) => {
                self.values.insert(name, value);
            }
            Err(reason) => {
                self.failure
                    .get_or_insert_with(|| format!("the view data `{name}` can't be serialized: {reason}").into());
            }
        }
    }

    /// Returns the template value under `name`, or `None` when there's none.
    #[inline]
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }

    /// Returns each name and value, in name order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.values.iter().map(|(name, value)| (name.as_str(), value))
    }

    /// Returns whether the data has no values.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Returns whether a value has the name.
    #[inline]
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }

    /// Returns the values, or the first value that failed to serialize.
    pub(crate) fn values(&self) -> Result<&BTreeMap<String, Value>, Error> {
        match &self.failure {
            Some(failure) => Err(Error::internal(DataError(Arc::clone(failure)))),
            None => Ok(&self.values),
        }
    }

    /// Returns the values as one template map.
    pub(crate) fn to_map(&self) -> Result<Value, Error> {
        Ok(Value::from_pairs(
            self.values()?
                .iter()
                .map(|(name, value)| (name.as_str(), value.clone())),
        ))
    }
}

/// View data nests, as in `data! { orders => [data! { total => 5 }] }`.
impl Serialize for ViewData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.failure {
            Some(failure) => Err(serde::ser::Error::custom(failure)),
            None => self.values.serialize(serializer),
        }
    }
}

/// A view's data couldn't be serialized.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct DataError(Arc<str>);

/// Conversion into a view's [`ViewData`], for [`view`](super::view)'s data
/// argument.
///
/// Every `Serialize` type implements it. A value that doesn't serialize to a
/// map, such as a number, fails when the view renders. `()` is no data.
pub trait IntoViewData {
    /// Converts the value into view data.
    fn into_view_data(self) -> ViewData;
}

impl<T: Serialize> IntoViewData for T {
    fn into_view_data(self) -> ViewData {
        let failed = |reason: String| ViewData {
            values: BTreeMap::new(),
            failure: Some(reason.into()),
        };
        let value = match to_value(&self) {
            Ok(value) => value,
            Err(reason) if reason.starts_with("the view data `") => return failed(reason),
            Err(reason) => return failed(format!("the view's data can't be serialized: {reason}")),
        };
        match value.kind() {
            ValueKind::Map => {
                let mut values = BTreeMap::new();
                let keys = match value.try_iter() {
                    Ok(keys) => keys,
                    Err(error) => return failed(format!("the view's data can't be read: {error}")),
                };
                for key in keys {
                    let Some(name) = key.as_str() else {
                        return failed(format!("a view's data must have text names, not `{key}`"));
                    };
                    match value.get_item(&key) {
                        Ok(item) => {
                            values.insert(name.to_owned(), item);
                        }
                        Err(error) => return failed(format!("the view data `{name}` can't be read: {error}")),
                    }
                }
                ViewData { values, failure: None }
            }
            ValueKind::None | ValueKind::Undefined => ViewData::new(),
            _ => failed(format!(
                "a view's data must be a struct or a map, not `{}`",
                value.kind()
            )),
        }
    }
}

/// Serializes a value into a template value, keeping trusted markup and
/// template objects as they are.
pub(crate) fn to_value(value: &impl Serialize) -> Result<Value, String> {
    let value = Value::from(Serde(value));
    if value.kind() == ValueKind::Invalid {
        let text = value.to_string();
        let reason = text
            .strip_prefix("<invalid value: ")
            .and_then(|text| text.strip_suffix('>'))
            .unwrap_or(&text);
        return Err(reason.to_owned());
    }
    Ok(value)
}

/// Builds a view's [`ViewData`] from the variables it names, from
/// `name => value` pairs, or from `"name" => value` pairs for names that
/// aren't identifiers.
///
/// ```rust
/// use kavi::view::data;
///
/// let users = vec!["Taylor"];
/// let data = data! { users, title => "Users", "page-title" => "All users" };
///
/// assert_eq!(data.get("title").and_then(|value| value.as_str()), Some("Users"));
/// assert!(data.contains("page-title"));
/// ```
///
/// Values are serialized as they are added, and rendering the view reports one
/// that can't be.
#[macro_export]
#[doc(hidden)]
macro_rules! __view_data {
    (@insert $data:ident;) => {};
    (@insert $data:ident; $name:ident => $value:expr $(, $($rest:tt)*)?) => {
        $data.insert($crate::view::__private::name(::core::stringify!($name)), &$value);
        $crate::__view_data!(@insert $data; $($($rest)*)?);
    };
    (@insert $data:ident; $name:literal => $value:expr $(, $($rest:tt)*)?) => {
        $data.insert($name, &$value);
        $crate::__view_data!(@insert $data; $($($rest)*)?);
    };
    (@insert $data:ident; $name:ident $(, $($rest:tt)*)?) => {
        $data.insert($crate::view::__private::name(::core::stringify!($name)), &$name);
        $crate::__view_data!(@insert $data; $($($rest)*)?);
    };
    () => {
        $crate::view::ViewData::new()
    };
    ($($tokens:tt)*) => {{
        let mut data = $crate::view::ViewData::new();
        $crate::__view_data!(@insert data; $($tokens)*);
        data
    }};
}
