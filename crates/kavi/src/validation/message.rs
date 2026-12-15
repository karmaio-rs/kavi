//! Validation messages: templates with placeholders, rendered once the field is known.

use std::{borrow::Cow, fmt};

/// A validation message: a template and the values for its placeholders.
///
/// A rule returns a `Message` when it rejects a value. Placeholders start
/// with a colon and are filled when the message is rendered for a field:
///
/// - `:attribute` is the field's label, or its name in words, so
///   `last_name` reads "last name". `:Attribute` capitalizes it, and
///   `:ATTRIBUTE` writes it in capitals.
/// - `:index` and `:position` are a list item's index, from 0, and its
///   position, from 1.
/// - Any other placeholder is a value the rule supplied with [`Message::with`],
///   such as `:min` or `:max`.
///
/// ```rust
/// use kavi::validation::Message;
///
/// let message = Message::new("The :attribute doesn't match the format for :country.")
///     .with("country", "CA");
/// assert_eq!(
///     message.render("postal code"),
///     "The postal code doesn't match the format for CA.",
/// );
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    template: Cow<'static, str>,
    values: Vec<(&'static str, String)>,
}

impl Message {
    /// Creates a message from a template.
    #[inline]
    pub fn new(template: impl Into<Cow<'static, str>>) -> Self {
        Self {
            template: template.into(),
            values: Vec::new(),
        }
    }

    /// Gives the `:name` placeholder a value, replacing any it already has.
    #[must_use]
    pub fn with(mut self, name: &'static str, value: impl fmt::Display) -> Self {
        let value = value.to_string();
        match self.values.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, existing)) => *existing = value,
            None => self.values.push((name, value)),
        }
        self
    }

    /// Returns a message with another template that keeps this message's values.
    ///
    /// Custom messages set with `.message(..)` replace the template this way,
    /// so they may use the rule's placeholders.
    #[must_use]
    pub fn retemplate(self, template: impl Into<Cow<'static, str>>) -> Self {
        Self {
            template: template.into(),
            values: self.values,
        }
    }

    /// Returns the message's template.
    #[inline]
    pub fn template(&self) -> &str {
        &self.template
    }

    /// Returns the value given to the `:name` placeholder.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(existing, _)| *existing == name)
            .map(|(_, value)| value.as_str())
    }

    /// Renders the message for a field named `attribute`.
    ///
    /// `:index` and `:position` stay as written unless the rule gave them values.
    pub fn render(&self, attribute: &str) -> String {
        self.render_at(attribute, None)
    }

    /// Renders the message for a field, filling `:index` and `:position` from `index`.
    pub(crate) fn render_at(&self, attribute: &str, index: Option<usize>) -> String {
        let template = self.template.as_ref();
        let mut out = String::with_capacity(template.len() + attribute.len());
        let mut rest = template;
        while let Some(colon) = rest.find(':') {
            out.push_str(&rest[..colon]);
            let after = &rest[colon + 1..];
            let length = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            let name = &after[..length];
            match self.placeholder(name, attribute, index) {
                Some(value) => out.push_str(&value),
                None => {
                    out.push(':');
                    out.push_str(name);
                }
            }
            rest = &after[length..];
        }
        out.push_str(rest);
        out
    }

    fn placeholder(&self, name: &str, attribute: &str, index: Option<usize>) -> Option<String> {
        if let Some(value) = self.value(name) {
            return Some(value.to_owned());
        }
        match name {
            "attribute" => Some(attribute.to_owned()),
            "Attribute" => Some(capitalize(attribute)),
            "ATTRIBUTE" => Some(attribute.to_uppercase()),
            "index" => index.map(|index| index.to_string()),
            "position" => index.map(|index| (index + 1).to_string()),
            _ => None,
        }
    }
}

impl From<&'static str> for Message {
    #[inline]
    fn from(template: &'static str) -> Self {
        Self::new(template)
    }
}

impl From<String> for Message {
    #[inline]
    fn from(template: String) -> Self {
        Self::new(template)
    }
}

/// Capitalizes the first letter of `text`.
pub(crate) fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Names a field path in words, as messages do without a label: `last_name` reads "last name".
pub(crate) fn humanize(path: &str) -> String {
    if path.is_empty() {
        return String::from("input");
    }
    path.replace('_', " ")
}
