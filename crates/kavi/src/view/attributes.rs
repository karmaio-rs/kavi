//! `attributes(..)`: the HTML attributes a macro component accepts and merges.

use std::{fmt, sync::Arc};

use minijinja::{
    Error, ErrorKind, State,
    value::{Enumerator, Kwargs, Object, ObjectRepr, Value, ValueKind, from_args},
};

use crate::http::html::push_escaped;

/// One attribute's value.
#[derive(Clone, Debug, PartialEq)]
enum Attribute {
    /// Text, escaped when displayed.
    Text(String),
    /// Trusted markup, displayed as it is.
    Safe(String),
    /// A bare attribute, such as `disabled`.
    Present,
}

/// HTML attributes, in order, displayed as `name="value"` pairs.
///
/// Text and numbers are escaped, `true` renders a bare attribute, and
/// `false`, `none`, and missing values leave the attribute out. `class`
/// accepts a list and maps of class names to conditions, and `style` a list
/// of declarations.
#[derive(Clone, Debug, Default)]
pub(crate) struct Attributes {
    entries: Vec<(String, Attribute)>,
}

impl Attributes {
    /// Reads attributes from a map, or from another `Attributes`.
    pub(crate) fn from_value(value: &Value) -> Result<Self, Error> {
        if let Some(attributes) = value.downcast_object_ref::<Self>() {
            return Ok(attributes.clone());
        }
        let mut attributes = Self::default();
        match value.kind() {
            ValueKind::Undefined | ValueKind::None => {}
            ValueKind::Map => {
                for key in value.try_iter()? {
                    let name = key.as_str().map(str::to_owned).unwrap_or_else(|| key.to_string());
                    let item = value.get_item(&key)?;
                    attributes.set(name, &item)?;
                }
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidOperation,
                    format!("`attributes(..)` takes a map of attributes, not {}", value.kind()),
                ));
            }
        }
        Ok(attributes)
    }

    fn set(&mut self, name: String, value: &Value) -> Result<(), Error> {
        if !valid_name(&name) {
            return Err(Error::new(
                ErrorKind::InvalidOperation,
                format!("`{name}` isn't a valid attribute name"),
            ));
        }
        let attribute = match name.as_str() {
            "class" => classes(value)?.map(Attribute::Text),
            "style" => styles(value)?.map(Attribute::Text),
            _ => single(value),
        };
        self.entries.retain(|(existing, _)| *existing != name);
        if let Some(attribute) = attribute {
            self.entries.push((name, attribute));
        }
        Ok(())
    }

    fn get(&self, name: &str) -> Option<&Attribute> {
        self.entries
            .iter()
            .find_map(|(existing, attribute)| (existing == name).then_some(attribute))
    }

    /// Applies defaults: `class` and `style` defaults come before these
    /// attributes' own values, and any other attribute replaces its default.
    fn merge(&self, defaults: Self) -> Self {
        let mut merged = defaults;
        for (name, attribute) in &self.entries {
            let joined = match (name.as_str(), merged.get(name), attribute) {
                ("class", Some(Attribute::Text(first)), Attribute::Text(second)) => {
                    Some(Attribute::Text(join(first, second, " ")))
                }
                ("style", Some(Attribute::Text(first)), Attribute::Text(second)) => {
                    Some(Attribute::Text(join(first.trim_end_matches(';'), second, "; ")))
                }
                _ => None,
            };
            let attribute = joined.unwrap_or_else(|| attribute.clone());
            match merged.entries.iter_mut().find(|(existing, _)| existing == name) {
                Some((_, existing)) => *existing = attribute,
                None => merged.entries.push((name.clone(), attribute)),
            }
        }
        merged
    }

    /// Renders the attributes, separated by spaces.
    pub(crate) fn markup(&self) -> String {
        let mut markup = String::new();
        for (name, attribute) in &self.entries {
            if !markup.is_empty() {
                markup.push(' ');
            }
            push_escaped(&mut markup, name);
            match attribute {
                Attribute::Present => {}
                Attribute::Text(text) => {
                    markup.push_str("=\"");
                    push_escaped(&mut markup, text);
                    markup.push('"');
                }
                Attribute::Safe(text) => {
                    // Safe markup can still end the quoted value, so its
                    // quotes are escaped; entities it already holds stay valid.
                    markup.push_str("=\"");
                    markup.push_str(&text.replace('"', "&quot;"));
                    markup.push('"');
                }
            }
        }
        markup
    }
}

/// Whether `name` can be written as an attribute name without changing the
/// tag: no whitespace, control characters, quotes, `<`, `>`, `/`, or `=`.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '<' | '>' | '/' | '='))
}

fn join(first: &str, second: &str, separator: &str) -> String {
    match (first.is_empty(), second.is_empty()) {
        (true, _) => second.to_owned(),
        (_, true) => first.to_owned(),
        _ => format!("{first}{separator}{second}"),
    }
}

/// A plain attribute's value, or `None` to leave it out.
fn single(value: &Value) -> Option<Attribute> {
    match value.kind() {
        ValueKind::Undefined | ValueKind::None => None,
        ValueKind::Bool => value.is_true().then_some(Attribute::Present),
        _ if value.is_safe() => Some(Attribute::Safe(value.to_string())),
        _ => Some(Attribute::Text(
            value.as_str().map_or_else(|| value.to_string(), str::to_owned),
        )),
    }
}

/// Class names from text, a list, or a map of names to conditions.
fn classes(value: &Value) -> Result<Option<String>, Error> {
    let mut names = Vec::new();
    collect_classes(value, &mut names)?;
    Ok((!names.is_empty()).then(|| names.join(" ")))
}

fn collect_classes(value: &Value, names: &mut Vec<String>) -> Result<(), Error> {
    match value.kind() {
        ValueKind::Undefined | ValueKind::None => {}
        ValueKind::Bool => {}
        ValueKind::Seq | ValueKind::Iterable => {
            for item in value.try_iter()? {
                collect_classes(&item, names)?;
            }
        }
        ValueKind::Map => {
            for key in value.try_iter()? {
                if value.get_item(&key)?.is_true() {
                    collect_classes(&key, names)?;
                }
            }
        }
        _ => {
            let text = value.to_string();
            names.extend(text.split_whitespace().map(str::to_owned));
        }
    }
    Ok(())
}

/// Style declarations from text or a list.
fn styles(value: &Value) -> Result<Option<String>, Error> {
    let declarations: Vec<String> = match value.kind() {
        ValueKind::Undefined | ValueKind::None | ValueKind::Bool => Vec::new(),
        ValueKind::Seq | ValueKind::Iterable => value
            .try_iter()?
            .filter(|item| !item.is_none() && !item.is_undefined())
            .map(|item| item.to_string().trim().trim_end_matches(';').to_owned())
            .filter(|item| !item.is_empty())
            .collect(),
        _ => vec![value.to_string().trim().trim_end_matches(';').to_owned()],
    };
    Ok((!declarations.is_empty()).then(|| declarations.join("; ")))
}

impl fmt::Display for Attributes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.markup())
    }
}

impl Object for Attributes {
    fn repr(self: &Arc<Self>) -> ObjectRepr {
        ObjectRepr::Map
    }

    fn get_value(self: &Arc<Self>, key: &Value) -> Option<Value> {
        self.get(key.as_str()?).map(to_value)
    }

    fn enumerate(self: &Arc<Self>) -> Enumerator {
        Enumerator::Values(self.entries.iter().map(|(name, _)| Value::from(name.clone())).collect())
    }

    fn is_true(self: &Arc<Self>) -> bool {
        !self.entries.is_empty()
    }

    fn render(self: &Arc<Self>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.markup())
    }

    fn call_method(self: &Arc<Self>, _state: &mut State<'_, '_>, method: &str, args: &[Value]) -> Result<Value, Error> {
        match method {
            "merge" => {
                let (defaults, options): (Option<Value>, Kwargs) = from_args(args)?;
                let mut merged = match defaults {
                    Some(defaults) => Self::from_value(&defaults)?,
                    None => Self::default(),
                };
                for name in options.args() {
                    let value: Value = options.get(name)?;
                    merged.set(name.to_owned(), &value)?;
                }
                Ok(Value::from_object(self.merge(merged)))
            }
            "only" | "except" => {
                let mut names = Vec::new();
                for arg in args {
                    match arg.kind() {
                        ValueKind::Seq | ValueKind::Iterable => {
                            for name in arg.try_iter()? {
                                names.push(name.as_str().map_or_else(|| name.to_string(), str::to_owned));
                            }
                        }
                        _ => names.push(arg.as_str().map_or_else(|| arg.to_string(), str::to_owned)),
                    }
                }
                let keep = method == "only";
                let entries = self
                    .entries
                    .iter()
                    .filter(|(name, _)| names.contains(name) == keep)
                    .cloned()
                    .collect();
                Ok(Value::from_object(Self { entries }))
            }
            "has" => {
                let (name,): (&str,) = from_args(args)?;
                Ok(Value::from(self.get(name).is_some()))
            }
            "get" => {
                let (name,): (&str,) = from_args(args)?;
                Ok(self.get(name).map_or_else(|| Value::from(()), to_value))
            }
            _ => Err(Error::from(ErrorKind::UnknownMethod)),
        }
    }
}

fn to_value(attribute: &Attribute) -> Value {
    match attribute {
        Attribute::Text(text) => Value::from(text.clone()),
        Attribute::Safe(text) => Value::from_safe_string(text.clone()),
        Attribute::Present => Value::from(true),
    }
}

/// `attributes(attrs)`: the attributes a component received, ready to merge
/// with its defaults and display.
pub(crate) fn attributes(value: Option<Value>) -> Result<Value, Error> {
    let attributes = match value {
        Some(value) => Attributes::from_value(&value)?,
        None => Attributes::default(),
    };
    Ok(Value::from_object(attributes))
}
