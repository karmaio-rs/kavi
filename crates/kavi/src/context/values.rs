use std::collections::BTreeMap;

use serde::Serialize;

/// Named, serializable fields that describe a unit of work.
///
/// Values identify what the work is about, such as a tenant, a user id, or a
/// trace id. They are meant to travel with the work into logs and, later,
/// across the queue boundary into jobs, so every value is serialized when it
/// is set. Use [`super::Context::insert`] for typed values that stay on the
/// worker.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(transparent)]
pub struct Values {
    entries: BTreeMap<String, serde_json::Value>,
}

impl Values {
    /// Sets a value, replacing any earlier value with the same key.
    ///
    /// # Errors
    /// Returns the serialization failure when `value` can't be represented as JSON.
    pub fn set(&mut self, key: impl Into<String>, value: impl Serialize) -> Result<(), serde_json::Error> {
        self.entries.insert(key.into(), serde_json::to_value(value)?);
        Ok(())
    }

    /// Returns the value set for `key`.
    #[inline]
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.entries.get(key)
    }

    /// Removes and returns the value set for `key`.
    #[inline]
    pub fn remove(&mut self, key: &str) -> Option<serde_json::Value> {
        self.entries.remove(key)
    }

    /// Iterates the values in key order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (&str, &serde_json::Value)> {
        self.entries.iter().map(|(key, value)| (key.as_str(), value))
    }

    /// Returns the number of values.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns whether no values are set.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
