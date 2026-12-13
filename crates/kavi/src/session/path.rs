//! Dot-notation keys over a session's values, such as `user.name` or `cart.items.0`.
//!
//! A segment names an object's entry, or, when it is a number, a list's item.

use serde_json::{Map, Value};

/// Returns the value at `key`, or `None` when any segment is missing.
pub(super) fn get<'a>(values: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    let mut segments = key.split('.');
    let mut current = values.get(segments.next()?)?;
    for segment in segments {
        current = match current {
            Value::Object(object) => object.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Stores `value` at `key`, creating the objects the key names.
///
/// A numeric segment replaces a list's item, or appends one when it is the
/// list's next index. Any other value in the way becomes an empty object.
pub(super) fn insert(values: &mut Map<String, Value>, key: &str, value: Value) {
    let mut segments = key.split('.');
    let first = segments.next().unwrap_or_default();
    let mut slot = values.entry(first).or_insert(Value::Null);
    for segment in segments {
        slot = child(slot, segment);
    }
    *slot = value;
}

/// Removes the value at `key`.
///
/// A list's item becomes `null` instead, so the items after it keep their indexes.
pub(super) fn forget(values: &mut Map<String, Value>, key: &str) {
    let Some((parent, last)) = key.rsplit_once('.') else {
        values.remove(key);
        return;
    };
    let mut segments = parent.split('.');
    let Some(mut current) = segments.next().and_then(|first| values.get_mut(first)) else {
        return;
    };
    for segment in segments {
        let next = match current {
            Value::Object(object) => object.get_mut(segment),
            Value::Array(items) => segment.parse::<usize>().ok().and_then(|index| items.get_mut(index)),
            _ => None,
        };
        let Some(next) = next else {
            return;
        };
        current = next;
    }
    match current {
        Value::Object(object) => {
            object.remove(last);
        }
        Value::Array(items) => {
            if let Some(item) = last.parse::<usize>().ok().and_then(|index| items.get_mut(index)) {
                *item = Value::Null;
            }
        }
        _ => {}
    }
}

/// Returns the place `segment` names inside `value`, creating it when it's missing.
fn child<'a>(value: &'a mut Value, segment: &str) -> &'a mut Value {
    let index = match &*value {
        Value::Array(items) => segment.parse::<usize>().ok().filter(|index| *index <= items.len()),
        _ => None,
    };
    match (value, index) {
        (Value::Array(items), Some(index)) => {
            if index == items.len() {
                items.push(Value::Null);
            }
            &mut items[index]
        }
        (Value::Object(object), _) => object.entry(segment).or_insert(Value::Null),
        (value, _) => {
            *value = Value::Object(Map::new());
            match value {
                Value::Object(object) => object.entry(segment).or_insert(Value::Null),
                _ => unreachable!("replaced with an object above"),
            }
        }
    }
}
