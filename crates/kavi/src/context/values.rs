use std::collections::{BTreeMap, BTreeSet};

use serde::{Serialize, Serializer};

/// Named, serializable fields that describe a unit of work.
///
/// Values identify what the work is about, such as a tenant, a user id, or a
/// trace id. They are meant to travel with the work into logs and, later,
/// across the queue boundary into jobs, so every value is serialized when it
/// is set. A hidden value travels with the work like any other, but log lines
/// leave it out. Use [`super::Context::insert`] for typed values that stay on
/// the worker.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Values {
    entries: BTreeMap<String, serde_json::Value>,
    /// The keys of the entries log lines leave out.
    hidden: BTreeSet<String>,
}

impl Values {
    /// Sets a value, replacing any earlier value with the same key.
    ///
    /// # Errors
    /// Returns the serialization failure when `value` can't be represented as JSON.
    pub fn set(&mut self, key: impl Into<String>, value: impl Serialize) -> Result<(), serde_json::Error> {
        let key = key.into();
        let value = serde_json::to_value(value)?;
        self.hidden.remove(&key);
        self.entries.insert(key, value);
        Ok(())
    }

    /// Sets a value that log lines leave out, replacing any earlier value with the same key.
    ///
    /// # Errors
    /// Returns the serialization failure when `value` can't be represented as JSON.
    pub fn set_hidden(&mut self, key: impl Into<String>, value: impl Serialize) -> Result<(), serde_json::Error> {
        let key = key.into();
        let value = serde_json::to_value(value)?;
        self.hidden.insert(key.clone());
        self.entries.insert(key, value);
        Ok(())
    }

    /// Returns the value set for `key`, hidden or not.
    #[inline]
    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.entries.get(key)
    }

    /// Returns whether the value set for `key` is hidden from log lines.
    #[inline]
    pub fn is_hidden(&self, key: &str) -> bool {
        self.hidden.contains(key)
    }

    /// Removes and returns the value set for `key`.
    pub fn remove(&mut self, key: &str) -> Option<serde_json::Value> {
        self.hidden.remove(key);
        self.entries.remove(key)
    }

    /// Iterates every value, hidden or not, in key order.
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = (&str, &serde_json::Value)> {
        self.entries.iter().map(|(key, value)| (key.as_str(), value))
    }

    /// Iterates the values log lines carry, in key order.
    pub fn logged(&self) -> impl Iterator<Item = (&str, &serde_json::Value)> {
        self.iter().filter(|(key, _)| !self.hidden.contains(*key))
    }

    /// Returns whether a log line carries any value.
    pub(crate) fn has_logged(&self) -> bool {
        self.entries.len() > self.hidden.len()
    }

    /// Returns the number of values, hidden or not.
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

/// Serializes every value, hidden or not, as one object.
impl Serialize for Values {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.entries.serialize(serializer)
    }
}
