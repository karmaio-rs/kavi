//! Query string editing for links and redirects.
//!
//! Existing parameters keep their original encoding. New parameters come from
//! any `Serialize` value that is a map, a struct, or a list of key-value pairs.
//! Adding or removing a parameter also affects its list and nested forms, so
//! replacing `tags` drops `tags[]` and `tags[0]`.

use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::Serialize;
use serde_json::Value;

use crate::Error;

/// Characters encoded in a query component: everything but unreserved characters.
const COMPONENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// Parameters to add to a query string, already encoded.
#[derive(Clone, Debug)]
pub(crate) struct Addition {
    /// The top-level names the addition replaces.
    names: Vec<String>,
    /// The encoded `name=value` segments.
    encoded: String,
}

impl Addition {
    /// Encodes a map, a struct, or a list of key-value pairs.
    ///
    /// # Errors
    /// Returns an error when the value doesn't serialize, or serializes to
    /// something other than a map or a list of pairs.
    pub(crate) fn new(query: impl Serialize) -> Result<Self, Error> {
        match serde_json::to_value(query).map_err(Error::internal)? {
            Value::Null => Ok(Self {
                names: Vec::new(),
                encoded: String::new(),
            }),
            Value::Object(map) => {
                let names = map.keys().cloned().collect();
                let encoded = serde_qs::to_string(&map).map_err(Error::internal)?;
                Ok(Self { names, encoded })
            }
            Value::Array(pairs) => {
                let mut names = Vec::with_capacity(pairs.len());
                let mut segments = Vec::with_capacity(pairs.len());
                for pair in pairs {
                    let (name, value) = match pair {
                        Value::Array(mut pair) if pair.len() == 2 => {
                            let value = pair.pop().unwrap_or(Value::Null);
                            (pair.pop().unwrap_or(Value::Null), value)
                        }
                        _ => return Err(shape()),
                    };
                    let Value::String(name) = name else {
                        return Err(shape());
                    };
                    let value = match value {
                        Value::Null => continue,
                        Value::String(value) => value,
                        Value::Bool(_) | Value::Number(_) => value.to_string(),
                        Value::Array(_) | Value::Object(_) => return Err(shape()),
                    };
                    segments.push(format!(
                        "{}={}",
                        utf8_percent_encode(&name, COMPONENT),
                        utf8_percent_encode(&value, COMPONENT)
                    ));
                    names.push(name);
                }
                Ok(Self {
                    names,
                    encoded: segments.join("&"),
                })
            }
            _ => Err(shape()),
        }
    }

    /// Applies the addition to an existing query, replacing parameters it names.
    pub(crate) fn apply(&self, query: Option<&str>) -> String {
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        let mut kept = without(query, &names);
        if !self.encoded.is_empty() {
            if !kept.is_empty() {
                kept.push('&');
            }
            kept.push_str(&self.encoded);
        }
        kept
    }
}

/// Removes the named parameters, and their list and nested forms, from a query.
pub(crate) fn without(query: Option<&str>, names: &[&str]) -> String {
    let Some(query) = query else {
        return String::new();
    };
    query
        .split('&')
        .filter(|segment| !segment.is_empty())
        .filter(|segment| {
            let key = segment.split_once('=').map_or(*segment, |(key, _)| key);
            let key = percent_decode_str(&key.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned();
            !names.iter().any(|name| is_param(&key, name))
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// Whether `key` is `name` or one of its list or nested forms.
fn is_param(key: &str, name: &str) -> bool {
    key == name || key.strip_prefix(name).is_some_and(|rest| rest.starts_with('['))
}

fn shape() -> Error {
    Error::internal(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "query parameters must serialize to a map, a struct, or a list of key-value pairs",
    ))
}
