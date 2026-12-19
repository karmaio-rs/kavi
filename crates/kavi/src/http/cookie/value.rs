//! The plain-text format of typed cookie values: one string, number, bool,
//! char, or unit variant, written as text without quotes.

use std::fmt::Display;
use std::str::FromStr;

use serde::de::{self, DeserializeOwned, IntoDeserializer, Visitor};
use serde::ser::{self, Impossible, Serialize};

/// Why a typed cookie's value couldn't be written or read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ValueError(String);

impl ValueError {
    /// Wraps the message of another format's error.
    #[inline]
    pub(crate) fn new(message: String) -> Self {
        Self(message)
    }
}

impl Display for ValueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValueError {}

impl ser::Error for ValueError {
    fn custom<T: Display>(message: T) -> Self {
        Self(message.to_string())
    }
}

impl de::Error for ValueError {
    fn custom<T: Display>(message: T) -> Self {
        Self(message.to_string())
    }
}

/// Writes a value as plain text.
///
/// # Errors
/// Returns a [`ValueError`] for anything but a string, number, bool, char,
/// unit variant, or an `Option` of one.
pub(crate) fn to_string<T: Serialize + ?Sized>(value: &T) -> Result<String, ValueError> {
    value.serialize(Plain)
}

/// Reads a value written by [`to_string`].
///
/// # Errors
/// Returns a [`ValueError`] when the text doesn't fit the type.
pub(crate) fn from_str<T: DeserializeOwned>(text: &str) -> Result<T, ValueError> {
    T::deserialize(Text(text))
}

fn unsupported(kind: &str) -> ValueError {
    ValueError(format!(
        "a plain cookie value can't hold {kind}; use a struct with named fields, which is sent as JSON"
    ))
}

/// Serializes one scalar to text.
struct Plain;

impl ser::Serializer for Plain {
    type Ok = String;
    type Error = ValueError;
    type SerializeSeq = Impossible<String, ValueError>;
    type SerializeTuple = Impossible<String, ValueError>;
    type SerializeTupleStruct = Impossible<String, ValueError>;
    type SerializeTupleVariant = Impossible<String, ValueError>;
    type SerializeMap = Impossible<String, ValueError>;
    type SerializeStruct = Impossible<String, ValueError>;
    type SerializeStructVariant = Impossible<String, ValueError>;

    fn serialize_bool(self, value: bool) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_i8(self, value: i8) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_i16(self, value: i16) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_i32(self, value: i32) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_i64(self, value: i64) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_i128(self, value: i128) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_u8(self, value: u8) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_u16(self, value: u16) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_u32(self, value: u32) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_u64(self, value: u64) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_u128(self, value: u128) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_f32(self, value: f32) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_f64(self, value: f64) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_char(self, value: char) -> Result<String, ValueError> {
        Ok(value.to_string())
    }

    fn serialize_str(self, value: &str) -> Result<String, ValueError> {
        Ok(value.to_owned())
    }

    fn serialize_bytes(self, _: &[u8]) -> Result<String, ValueError> {
        Err(unsupported("bytes"))
    }

    fn serialize_none(self) -> Result<String, ValueError> {
        Ok(String::new())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<String, ValueError> {
        let text = value.serialize(Plain)?;
        if text.is_empty() {
            // An empty value reads back as `None`.
            return Err(unsupported("an empty value inside `Some`"));
        }
        Ok(text)
    }

    fn serialize_unit(self) -> Result<String, ValueError> {
        Err(unsupported("`()`"))
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<String, ValueError> {
        Err(unsupported("a unit struct"))
    }

    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result<String, ValueError> {
        Ok(variant.to_owned())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Result<String, ValueError> {
        value.serialize(Plain)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<String, ValueError> {
        Err(unsupported("an enum variant with data"))
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, ValueError> {
        Err(unsupported("a list"))
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, ValueError> {
        Err(unsupported("a tuple"))
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeTupleStruct, ValueError> {
        Err(unsupported("a tuple struct"))
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, ValueError> {
        Err(unsupported("an enum variant with data"))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, ValueError> {
        Err(unsupported("a map"))
    }

    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, ValueError> {
        Err(unsupported("a struct"))
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, ValueError> {
        Err(unsupported("an enum variant with data"))
    }
}

/// Deserializes one scalar from text.
struct Text<'a>(&'a str);

impl Text<'_> {
    fn parse<T: FromStr>(&self, kind: &str) -> Result<T, ValueError> {
        self.0
            .parse()
            .map_err(|_| ValueError(format!("`{}` isn't {kind}", self.0)))
    }
}

macro_rules! parse_number {
    ($($method:ident => $visit:ident, $kind:literal;)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueError> {
                visitor.$visit(self.parse($kind)?)
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for Text<'_> {
    type Error = ValueError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueError> {
        visitor.visit_str(self.0)
    }

    parse_number! {
        deserialize_bool => visit_bool, "a bool";
        deserialize_i8 => visit_i8, "a number";
        deserialize_i16 => visit_i16, "a number";
        deserialize_i32 => visit_i32, "a number";
        deserialize_i64 => visit_i64, "a number";
        deserialize_i128 => visit_i128, "a number";
        deserialize_u8 => visit_u8, "a number";
        deserialize_u16 => visit_u16, "a number";
        deserialize_u32 => visit_u32, "a number";
        deserialize_u64 => visit_u64, "a number";
        deserialize_u128 => visit_u128, "a number";
        deserialize_f32 => visit_f32, "a number";
        deserialize_f64 => visit_f64, "a number";
        deserialize_char => visit_char, "a character";
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ValueError> {
        if self.0.is_empty() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, _: &'static str, visitor: V) -> Result<V::Value, ValueError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, ValueError> {
        // A string deserializer reads unit variants by name.
        let variant: de::value::StrDeserializer<'_, ValueError> = self.0.into_deserializer();
        de::Deserializer::deserialize_enum(variant, "", &[], visitor)
    }

    serde::forward_to_deserialize_any! {
        str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct identifier ignored_any
    }
}
