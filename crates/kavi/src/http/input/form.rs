//! The form tree: URL-encoded, multipart, and query-string fields grouped by their bracketed names.
//!
//! A field named `address[city]` lands in the `city` entry of the `address`
//! group, `items[0][sku]` in the first item of `items`, and `tags[]` after the
//! last item of `tags`. A later value for the same name replaces an earlier one.

use std::{borrow::Cow, fmt::Write};

use percent_encoding::{percent_decode, utf8_percent_encode};
use serde_json::{Map, Value};

use super::{error::InputError, upload::UploadedFile};

/// Why URL-encoded input can't become a form tree.
#[derive(Clone, Debug)]
pub(crate) enum FormProblem {
    MalformedKey(String),
    TooManyFields(usize),
}

impl From<FormProblem> for InputError {
    fn from(problem: FormProblem) -> Self {
        match problem {
            FormProblem::MalformedKey(key) => Self::MalformedKey(key),
            FormProblem::TooManyFields(limit) => Self::TooManyFields { limit },
        }
    }
}
use crate::http::query::COMPONENT;

/// The deepest nesting a field name may use, as in `a[b][c]`.
const MAX_DEPTH: usize = 32;

/// One value in the form tree.
#[derive(Debug)]
pub(crate) enum Node {
    Text(String),
    Group(Group),
    File(UploadedFile),
}

/// Fields or list items, in the order they first arrived.
#[derive(Debug, Default)]
pub(crate) struct Group {
    entries: Vec<(Key, Node)>,
}

/// How a group names one of its entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Name(String),
    Index(usize),
}

/// One bracketed part of a field name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Segment {
    Name(String),
    Index(usize),
    /// `[]`: after the last item.
    Append,
}

impl Group {
    /// Returns the entries in arrival order.
    #[inline]
    pub(crate) fn entries(&self) -> &[(Key, Node)] {
        &self.entries
    }

    /// Returns the entries as indexed list items in index order, or `None` when any entry is named.
    pub(crate) fn items(&self) -> Option<Vec<(usize, &Node)>> {
        let mut items = self
            .entries
            .iter()
            .map(|(key, node)| match key {
                Key::Index(index) => Some((*index, node)),
                Key::Name(_) => None,
            })
            .collect::<Option<Vec<_>>>()?;
        items.sort_by_key(|(index, _)| *index);
        Some(items)
    }

    /// Returns the top-level text field `name`.
    pub(crate) fn text(&self, name: &str) -> Option<&str> {
        self.entries.iter().find_map(|(key, node)| match (key, node) {
            (Key::Name(key), Node::Text(text)) if key == name => Some(text.as_str()),
            _ => None,
        })
    }

    /// Stores `value` under the field name's segments, replacing what was there.
    pub(crate) fn insert(&mut self, segments: &[Segment], value: Node) {
        let Some((first, rest)) = segments.split_first() else {
            return;
        };
        let key = match first {
            Segment::Name(name) => Key::Name(name.clone()),
            Segment::Index(index) => Key::Index(*index),
            Segment::Append => Key::Index(self.next_index()),
        };
        if rest.is_empty() {
            self.set(key, value);
            return;
        }
        let entry = self.entry(key);
        if !matches!(entry, Node::Group(_)) {
            *entry = Node::Group(Group::default());
        }
        if let Node::Group(group) = entry {
            group.insert(rest, value);
        }
    }

    fn next_index(&self) -> usize {
        self.entries
            .iter()
            .filter_map(|(key, _)| match key {
                Key::Index(index) => Some(index + 1),
                Key::Name(_) => None,
            })
            .max()
            .unwrap_or(0)
    }

    fn position(&self, key: &Key) -> Option<usize> {
        // Fields usually arrive grouped, so the match is most often the last entry.
        self.entries.iter().rposition(|(existing, _)| existing == key)
    }

    fn set(&mut self, key: Key, value: Node) {
        match self.position(&key) {
            Some(index) => self.entries[index].1 = value,
            None => self.entries.push((key, value)),
        }
    }

    fn entry(&mut self, key: Key) -> &mut Node {
        let index = self.position(&key).unwrap_or_else(|| {
            self.entries.push((key, Node::Group(Group::default())));
            self.entries.len() - 1
        });
        &mut self.entries[index].1
    }
}

impl Key {
    /// Returns the key as a field name.
    pub(crate) fn as_str(&self) -> Cow<'_, str> {
        match self {
            Self::Name(name) => Cow::Borrowed(name),
            Self::Index(index) => Cow::Owned(index.to_string()),
        }
    }
}

/// Converts a form tree to JSON, leaving out files.
///
/// A group whose entries are the list indexes `0..n` becomes a list, and any
/// other group an object.
#[cfg(feature = "session")]
pub(crate) fn to_json(group: &Group) -> Map<String, Value> {
    let mut object = Map::new();
    for (key, node) in group.entries() {
        if let Some(value) = node_to_json(node) {
            object.insert(key.as_str().into_owned(), value);
        }
    }
    object
}

#[cfg(feature = "session")]
fn node_to_json(node: &Node) -> Option<Value> {
    match node {
        Node::Text(text) => Some(Value::String(text.clone())),
        Node::File(_) => None,
        Node::Group(group) => {
            let contiguous = group.items().filter(|items| {
                !items.is_empty()
                    && items
                        .iter()
                        .enumerate()
                        .all(|(position, (index, _))| position == *index)
            });
            Some(match contiguous {
                Some(items) => Value::Array(items.into_iter().filter_map(|(_, node)| node_to_json(node)).collect()),
                None => Value::Object(to_json(group)),
            })
        }
    }
}

/// Splits a field name such as `items[0][sku]` into its segments.
///
/// # Errors
/// Returns [`FormProblem::MalformedKey`] when brackets are unbalanced, nested,
/// or followed by other text, when the name before them is empty, or when the
/// name nests deeper than 32 levels.
pub(crate) fn parse_key(key: &str) -> Result<Vec<Segment>, FormProblem> {
    let malformed = || FormProblem::MalformedKey(key.to_owned());
    let (name, mut rest) = key.find('[').map_or((key, ""), |start| key.split_at(start));
    if name.is_empty() || name.contains(']') {
        return Err(malformed());
    }
    let mut segments = vec![Segment::Name(name.to_owned())];
    while let Some(group) = rest.strip_prefix('[') {
        let (inner, after) = group.split_once(']').ok_or_else(malformed)?;
        if inner.contains('[') || segments.len() == MAX_DEPTH {
            return Err(malformed());
        }
        segments.push(match inner {
            "" => Segment::Append,
            digits if digits.bytes().all(|byte| byte.is_ascii_digit()) => digits
                .parse()
                .map_or_else(|_| Segment::Name(digits.to_owned()), Segment::Index),
            name => Segment::Name(name.to_owned()),
        });
        rest = after;
    }
    if rest.is_empty() {
        Ok(segments)
    } else {
        Err(malformed())
    }
}

/// Parses URL-encoded pairs, such as a query string or a form body, into a tree.
///
/// Pairs with an empty name are skipped. Names and values are decoded with `+`
/// as a space, and invalid UTF-8 is replaced.
///
/// # Errors
/// Returns [`FormProblem::MalformedKey`] for a malformed name, and
/// [`FormProblem::TooManyFields`] when there are more than `max_fields` pairs.
pub(crate) fn parse_urlencoded(input: &[u8], max_fields: Option<usize>) -> Result<Group, FormProblem> {
    let mut group = Group::default();
    let mut count = 0;
    for pair in input.split(|&byte| byte == b'&').filter(|pair| !pair.is_empty()) {
        let (name, value) = match pair.iter().position(|&byte| byte == b'=') {
            Some(at) => (&pair[..at], &pair[at + 1..]),
            None => (pair, &[][..]),
        };
        let name = decode(name);
        if name.is_empty() {
            continue;
        }
        count += 1;
        if let Some(limit) = max_fields
            && count > limit
        {
            return Err(FormProblem::TooManyFields(limit));
        }
        group.insert(&parse_key(&name)?, Node::Text(decode(value).into_owned()));
    }
    Ok(group)
}

/// Decodes one URL-encoded component.
fn decode(component: &[u8]) -> Cow<'_, str> {
    if component.contains(&b'+') {
        let spaced: Vec<u8> = component
            .iter()
            .map(|&byte| if byte == b'+' { b' ' } else { byte })
            .collect();
        return Cow::Owned(percent_decode(&spaced).decode_utf8_lossy().into_owned());
    }
    percent_decode(component).decode_utf8_lossy()
}

/// Encodes a map as URL-encoded pairs, nesting with brackets: `a[b]=1&tags[0]=x`.
///
/// Nulls are left out; booleans and numbers are written as text.
pub(crate) fn encode(map: &Map<String, Value>) -> String {
    let mut encoded = String::new();
    for (name, value) in map {
        encode_value(&mut encoded, name, value);
    }
    encoded
}

fn encode_value(encoded: &mut String, name: &str, value: &Value) {
    let text = match value {
        Value::Null => return,
        Value::Bool(value) => Cow::Owned(value.to_string()),
        Value::Number(value) => Cow::Owned(value.to_string()),
        Value::String(value) => Cow::Borrowed(value.as_str()),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                encode_value(encoded, &format!("{name}[{index}]"), item);
            }
            return;
        }
        Value::Object(fields) => {
            for (field, item) in fields {
                encode_value(encoded, &format!("{name}[{field}]"), item);
            }
            return;
        }
    };
    if !encoded.is_empty() {
        encoded.push('&');
    }
    let _ = write!(
        encoded,
        "{}={}",
        utf8_percent_encode(name, COMPONENT),
        utf8_percent_encode(&text, COMPONENT)
    );
}
