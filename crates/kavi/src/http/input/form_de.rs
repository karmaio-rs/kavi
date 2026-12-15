//! Decodes a form tree into a type, parsing typed values from text.
//!
//! Forms carry only text, lists, groups, and files, so a field asked for as a
//! number or a boolean is parsed from its text: `"42"` fills a `u32`, and
//! `on`, `off`, `true`, `false`, `1`, and `0` fill a `bool`. Text transforms
//! run once per value, before anything reads it, so a value they turn null
//! counts as missing.

use std::borrow::Cow;

use serde::de::{
    self, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess, SeqAccess, VariantAccess, Visitor,
    value::CowStrDeserializer,
};

use super::{
    InvalidInput,
    decode::{self, Catch, Decode},
    error::{DeError, Expect, Problem},
    form::{Group, Key, Node},
    path::Chain,
    transform::Transforms,
    upload::{self, UploadedFile},
};

/// Decodes `T` from the tree's root group, collecting every error.
pub(crate) fn decode<T: Decode>(root: &Group, transforms: &Transforms) -> Result<T, InvalidInput> {
    let chain = Chain::Root;
    decode::reset();
    let partial = <T::Partial as de::Deserialize>::deserialize(ValueDe {
        value: Resolved::Group(root),
        chain: &chain,
        transforms,
    })
    .map_err(DeError::into_invalid)?;
    decode::finish_root(partial)
}

/// A node after its text has been transformed.
enum Resolved<'de> {
    Null,
    Text(Cow<'de, str>),
    Group(&'de Group),
    File(&'de UploadedFile),
}

/// Deserializes one resolved value at a path.
struct ValueDe<'de, 'c> {
    value: Resolved<'de>,
    chain: &'c Chain<'c>,
    transforms: &'c Transforms,
}

impl<'de, 'c> ValueDe<'de, 'c> {
    fn new(node: &'de Node, chain: &'c Chain<'c>, transforms: &'c Transforms) -> Self {
        let value = match node {
            Node::Text(text) => transforms
                .apply(chain, Cow::Borrowed(text.as_str()))
                .map_or(Resolved::Null, Resolved::Text),
            Node::Group(group) => Resolved::Group(group),
            Node::File(file) => Resolved::File(file),
        };
        Self {
            value,
            chain,
            transforms,
        }
    }

    fn fail(&self, problem: Problem) -> DeError {
        DeError::at(self.chain, problem)
    }

    /// The failure for a value that isn't the `expect`ed kind: missing when null.
    fn mismatch(&self, expect: Expect) -> DeError {
        match self.value {
            Resolved::Null => self.fail(Problem::Required),
            _ => self.fail(Problem::Mismatch(Some(expect))),
        }
    }

    /// Returns the text, or the failure for a value that isn't text.
    fn text(&self, expect: Expect) -> Result<&str, DeError> {
        match &self.value {
            Resolved::Text(text) => Ok(text),
            _ => Err(self.mismatch(expect)),
        }
    }

    /// Parses the text as a typed scalar.
    fn parse<T: std::str::FromStr>(&self, expect: Expect) -> Result<T, DeError> {
        self.text(expect)?
            .trim()
            .parse()
            .map_err(|_| self.fail(Problem::Mismatch(Some(expect))))
    }

    fn located<T>(&self, result: Result<T, DeError>, expect: Expect) -> Result<T, DeError> {
        result.map_err(|error| error.locate(self.chain, Some(expect)))
    }

    fn group(&self, expect: Expect) -> Result<&'de Group, DeError> {
        match self.value {
            Resolved::Group(group) => Ok(group),
            _ => Err(self.mismatch(expect)),
        }
    }
}

/// Parses form text as a boolean.
fn parse_bool(text: &str) -> Option<bool> {
    const TRUE: [&str; 4] = ["1", "true", "on", "yes"];
    const FALSE: [&str; 4] = ["0", "false", "off", "no"];
    let text = text.trim();
    if TRUE.iter().any(|word| text.eq_ignore_ascii_case(word)) {
        Some(true)
    } else if FALSE.iter().any(|word| text.eq_ignore_ascii_case(word)) {
        Some(false)
    } else {
        None
    }
}

macro_rules! scalar {
    ($($method:ident => $ty:ty, $visit:ident, $expect:ident);* $(;)?) => {
        $(fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
            let value = self.parse::<$ty>(Expect::$expect)?;
            self.located(visitor.$visit(value), Expect::$expect)
        })*
    };
}

impl<'de> de::Deserializer<'de> for ValueDe<'de, '_> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let result = match &self.value {
            Resolved::Null => visitor.visit_unit(),
            Resolved::Text(_) => return self.deserialize_str(visitor),
            Resolved::Group(group) if group.items().is_some() => return self.deserialize_seq(visitor),
            Resolved::Group(_) => return self.deserialize_map(visitor),
            Resolved::File(_) => return Err(self.fail(Problem::Mismatch(Some(Expect::Value)))),
        };
        self.located(result, Expect::Value)
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let value = parse_bool(self.text(Expect::Boolean)?)
            .ok_or_else(|| self.fail(Problem::Mismatch(Some(Expect::Boolean))))?;
        self.located(visitor.visit_bool(value), Expect::Boolean)
    }

    scalar! {
        deserialize_i8 => i8, visit_i8, Integer;
        deserialize_i16 => i16, visit_i16, Integer;
        deserialize_i32 => i32, visit_i32, Integer;
        deserialize_i64 => i64, visit_i64, Integer;
        deserialize_i128 => i128, visit_i128, Integer;
        deserialize_u8 => u8, visit_u8, Integer;
        deserialize_u16 => u16, visit_u16, Integer;
        deserialize_u32 => u32, visit_u32, Integer;
        deserialize_u64 => u64, visit_u64, Integer;
        deserialize_u128 => u128, visit_u128, Integer;
        deserialize_f32 => f32, visit_f32, Number;
        deserialize_f64 => f64, visit_f64, Number;
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let mut chars = self.text(Expect::Text)?.chars();
        match (chars.next(), chars.next()) {
            (Some(value), None) => self.located(visitor.visit_char(value), Expect::Text),
            _ => Err(self.fail(Problem::Mismatch(Some(Expect::Text)))),
        }
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let result = match &self.value {
            Resolved::Text(Cow::Borrowed(text)) => visitor.visit_borrowed_str(text),
            Resolved::Text(Cow::Owned(text)) => visitor.visit_str(text),
            _ => return Err(self.mismatch(Expect::Text)),
        };
        self.located(result, Expect::Text)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let result = visitor.visit_bytes(self.text(Expect::Text)?.as_bytes());
        self.located(result, Expect::Text)
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match self.value {
            Resolved::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match &self.value {
            Resolved::Null => visitor.visit_unit(),
            Resolved::Text(text) if text.is_empty() => visitor.visit_unit(),
            _ => Err(self.fail(Problem::Mismatch(Some(Expect::Value)))),
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(self, _: &'static str, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, DeError> {
        if name == decode::LEAF || name == decode::SHAPE {
            // The tree's values are independent, so a failed one is caught and
            // the partial value carries it while decoding goes on.
            let chain = self.chain;
            return visitor.visit_newtype_struct(Catch::new(self, move |error: &DeError| {
                decode::catch(error.clone().locate(chain, None));
            }));
        }
        if name != upload::MARKER {
            return visitor.visit_newtype_struct(self);
        }
        match self.value {
            Resolved::File(file) => {
                upload::offer(file.clone());
                self.located(visitor.visit_unit(), Expect::File)
            }
            _ => Err(self.mismatch(Expect::File)),
        }
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let items = self
            .group(Expect::List)?
            .items()
            .ok_or_else(|| self.mismatch(Expect::List))?;
        let mut access = Items {
            items: items.into_iter(),
            chain: self.chain,
            transforms: self.transforms,
        };
        let result = visitor.visit_seq(&mut access);
        self.located(result, Expect::List)
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: usize,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let group = self.group(Expect::Object)?;
        let result = visitor.visit_map(Fields {
            entries: group.entries().iter(),
            pending: None,
            chain: self.chain,
            transforms: self.transforms,
        });
        self.located(result, Expect::Object)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        self.deserialize_map(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        let result = match &self.value {
            Resolved::Text(text) => {
                let text: CowStrDeserializer<'_, DeError> = text.clone().into_deserializer();
                visitor.visit_enum(text)
            }
            Resolved::Group(group) => match group.entries() {
                [(key, node)] => visitor.visit_enum(Variant {
                    key: key.as_str(),
                    node,
                    chain: self.chain,
                    transforms: self.transforms,
                }),
                _ => Err(self.fail(Problem::Mismatch(Some(Expect::Choice)))),
            },
            _ => Err(self.mismatch(Expect::Choice)),
        };
        self.located(result, Expect::Choice)
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        visitor.visit_unit()
    }
}

/// The fields of a group, for a map or a struct.
struct Fields<'de, 'c, I> {
    entries: I,
    pending: Option<(Cow<'de, str>, &'de Node)>,
    chain: &'c Chain<'c>,
    transforms: &'c Transforms,
}

impl<'de, I> MapAccess<'de> for Fields<'de, '_, I>
where
    I: Iterator<Item = &'de (Key, Node)>,
{
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, DeError> {
        let Some((key, node)) = self.entries.next() else {
            return Ok(None);
        };
        let key = key.as_str();
        let value = match &key {
            Cow::Borrowed(key) => seed.deserialize(de::value::BorrowedStrDeserializer::<DeError>::new(key)),
            Cow::Owned(key) => seed.deserialize(de::value::StrDeserializer::<DeError>::new(key)),
        }?;
        self.pending = Some((key, node));
        Ok(Some(value))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, DeError> {
        let (key, node) = self.pending.take().expect("serde asks for a key before its value");
        let chain = self.chain.field(&key);
        seed.deserialize(ValueDe::new(node, &chain, self.transforms))
    }
}

/// The items of a group, in index order, for a list.
struct Items<'c, I> {
    items: I,
    chain: &'c Chain<'c>,
    transforms: &'c Transforms,
}

impl<'de, I> SeqAccess<'de> for Items<'_, I>
where
    I: Iterator<Item = (usize, &'de Node)> + ExactSizeIterator,
{
    type Error = DeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>, DeError> {
        let Some((index, node)) = self.items.next() else {
            return Ok(None);
        };
        let chain = self.chain.index(index);
        seed.deserialize(ValueDe::new(node, &chain, self.transforms)).map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.items.len())
    }
}

/// An enum variant given as a group with a single entry, such as `shipping[pickup][store]=12`.
struct Variant<'de, 'c> {
    key: Cow<'de, str>,
    node: &'de Node,
    chain: &'c Chain<'c>,
    transforms: &'c Transforms,
}

impl<'de, 'c> EnumAccess<'de> for Variant<'de, 'c> {
    type Error = DeError;
    type Variant = ValueDe<'de, 'c>;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self::Variant), DeError> {
        let variant: CowStrDeserializer<'_, DeError> = self.key.into_deserializer();
        let variant = seed.deserialize(variant)?;
        // The variant's value is decoded at the enum's own path.
        Ok((variant, ValueDe::new(self.node, self.chain, self.transforms)))
    }
}

impl<'de> VariantAccess<'de> for ValueDe<'de, '_> {
    type Error = DeError;

    fn unit_variant(self) -> Result<(), DeError> {
        <() as de::Deserialize>::deserialize(self)
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, DeError> {
        seed.deserialize(self)
    }

    fn tuple_variant<V: Visitor<'de>>(self, length: usize, visitor: V) -> Result<V::Value, DeError> {
        de::Deserializer::deserialize_tuple(self, length, visitor)
    }

    fn struct_variant<V: Visitor<'de>>(self, fields: &'static [&'static str], visitor: V) -> Result<V::Value, DeError> {
        de::Deserializer::deserialize_struct(self, "", fields, visitor)
    }
}
