//! ArgValues that fill a route's parameters when linking to it.
//!
//! A controller declares how its links are checked through
//! [`crate::dispatch::Controller::Params`]: [`Untyped`] controllers take
//! untyped forms, and `#[controller(params = T)]` controllers take a `T`
//! ([`Typed`]). [`RouteArgs`] connects the two, so `url::route` accepts only
//! the forms a controller allows.

use std::{any::type_name, borrow::Cow, fmt, marker::PhantomData};

use serde::{
    Deserialize, Serialize,
    de::{self, Visitor},
};
use serde_json::Value as Json;

use super::UrlError;

/// How a controller's links fill its route's parameters.
///
/// Implemented only by [`Untyped`] and [`Typed`].
pub trait ParamsKind: sealed::Sealed + 'static {
    /// The field names the route's captures must match, for typed parameters.
    #[doc(hidden)]
    fn fields() -> ParamFields;
}

mod sealed {
    pub trait Sealed {}
}

/// What a controller's parameter type requires of its route's captures.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParamFields {
    /// Any captures, filled by untyped forms.
    Untyped,
    /// Captures named exactly like these fields.
    Struct {
        ty: &'static str,
        fields: &'static [&'static str],
        /// The fields a value must have, which can't take an optional
        /// capture, or `None` when they couldn't be found.
        required: Option<Box<[&'static str]>>,
    },
    /// The parameter type is not a struct with named fields.
    NotStruct { ty: &'static str },
}

/// Links that take untyped forms: a single [`RouteArg`], a tuple of them
/// in parameter order, or `(name, value)` pairs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Untyped;

/// Links that take a `P`, whose fields name the route's parameters.
///
/// `#[controller(params = P)]` sets it. `P` derives `Serialize`, to fill
/// links, and `Deserialize`, to read the parameters of a request.
pub struct Typed<P>(PhantomData<fn() -> P>);

impl sealed::Sealed for Untyped {}
impl<P> sealed::Sealed for Typed<P> {}

impl ParamsKind for Untyped {
    #[inline]
    fn fields() -> ParamFields {
        ParamFields::Untyped
    }
}

impl<P: Serialize + for<'de> Deserialize<'de> + 'static> ParamsKind for Typed<P> {
    fn fields() -> ParamFields {
        let ty = type_name::<P>();
        match P::deserialize(FieldNames) {
            Err(FieldsFound(Some(fields))) => ParamFields::Struct {
                ty,
                fields,
                required: required_fields::<P>(),
            },
            _ => ParamFields::NotStruct { ty },
        }
    }
}

/// A value that can fill a route parameter in an untyped link.
///
/// Implement it for your own types, such as models, to pass them directly, as
/// in `url::route(users::show, &user)`.
pub trait RouteArg {
    /// The value as it appears in the URL, before encoding.
    fn to_route_arg(&self) -> Cow<'_, str>;

    /// The value for a capture that may name a field, as `{post:slug}` does.
    /// For a model, the value is that field; for other values, the value
    /// itself. The error explains why the value can't fill the capture.
    #[doc(hidden)]
    fn __to_route_field(&self, field: Option<&str>) -> Result<Cow<'_, str>, String> {
        let _ = field;
        Ok(self.to_route_arg())
    }
}

macro_rules! display_route_arg {
    ($($ty:ty),* $(,)?) => {
        $(impl RouteArg for $ty {
            #[inline]
            fn to_route_arg(&self) -> Cow<'_, str> {
                Cow::Owned(self.to_string())
            }
        })*
    };
}

display_route_arg!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize, bool, char
);

impl RouteArg for str {
    #[inline]
    fn to_route_arg(&self) -> Cow<'_, str> {
        Cow::Borrowed(self)
    }
}

impl RouteArg for String {
    #[inline]
    fn to_route_arg(&self) -> Cow<'_, str> {
        Cow::Borrowed(self)
    }
}

impl RouteArg for Cow<'_, str> {
    #[inline]
    fn to_route_arg(&self) -> Cow<'_, str> {
        Cow::Borrowed(self)
    }
}

impl<T: RouteArg + ?Sized> RouteArg for &T {
    #[inline]
    fn to_route_arg(&self) -> Cow<'_, str> {
        (**self).to_route_arg()
    }

    #[inline]
    fn __to_route_field(&self, field: Option<&str>) -> Result<Cow<'_, str>, String> {
        (**self).__to_route_field(field)
    }
}

/// `None` leaves out an optional parameter, as an empty value does.
impl<T: RouteArg> RouteArg for Option<T> {
    #[inline]
    fn to_route_arg(&self) -> Cow<'_, str> {
        self.as_ref().map_or(Cow::Borrowed(""), T::to_route_arg)
    }

    #[inline]
    fn __to_route_field(&self, field: Option<&str>) -> Result<Cow<'_, str>, String> {
        self.as_ref()
            .map_or(Ok(Cow::Borrowed("")), |value| value.__to_route_field(field))
    }
}

/// A value kept until its capture says which of a model's fields fills it.
type Value<'a> = Box<dyn RouteArg + 'a>;

/// Route parameters by position and by name.
#[doc(hidden)]
#[derive(Default)]
pub struct ArgValues<'a> {
    positional: Vec<Value<'a>>,
    named: Vec<(String, Value<'a>)>,
}

impl fmt::Debug for ArgValues<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ArgValues")
            .field("positional", &self.positional.len())
            .field(
                "named",
                &self.named.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl<'a> ArgValues<'a> {
    /// Creates values from positional values and named ones, such as a
    /// template's arguments.
    #[cfg(feature = "views")]
    pub(crate) fn from_parts(positional: Vec<Value<'a>>, named: Vec<(String, Value<'a>)>) -> Self {
        Self { positional, named }
    }

    /// Takes the value for a capture: the one named after it, or else the next
    /// positional value.
    fn take(&mut self, name: &str) -> Option<Value<'a>> {
        match self.named.iter().position(|(key, _)| key == name) {
            Some(index) => Some(self.named.remove(index).1),
            None if !self.positional.is_empty() => Some(self.positional.remove(0)),
            None => None,
        }
    }

    /// Resolves the values of a route's captures, named and in order.
    ///
    /// Each value is converted for its capture's field. Named values that no
    /// capture takes are returned for the query string.
    pub(super) fn resolve<'c>(
        mut self,
        captures: impl IntoIterator<Item = (&'c str, Option<&'c str>)>,
    ) -> Result<Resolved, UrlError> {
        let mut values = Vec::new();
        for (name, field) in captures {
            let value = match self.take(name) {
                Some(value) => Some(
                    value
                        .__to_route_field(field)
                        .map_err(|reason| UrlError::InvalidParameter {
                            name: name.to_owned(),
                            reason,
                        })?
                        .into_owned(),
                ),
                None => None,
            };
            values.push((name.to_owned(), value.filter(|value| !value.is_empty())));
        }
        if !self.positional.is_empty() {
            return Err(UrlError::TooManyParameters {
                extra: self.positional.len(),
            });
        }
        let query = self
            .named
            .into_iter()
            .map(|(name, value)| (name, value.to_route_arg().into_owned()))
            .collect();
        Ok(Resolved { values, query })
    }
}

/// A route's capture values, and leftover named values for the query string.
pub(super) struct Resolved {
    values: Vec<(String, Option<String>)>,
    pub(super) query: Vec<(String, String)>,
}

impl Resolved {
    /// The value for a capture, if one was given and is not empty.
    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find_map(|(capture, value)| (capture == name).then_some(value.as_deref()))
            .flatten()
    }
}

/// ArgValues for a route's parameters, in a form the controller's [`ParamsKind`] allows.
///
/// Untyped controllers take `()`, a single [`RouteArg`], a tuple of two to
/// six of them in parameter order, or arrays, slices, and vectors of
/// `(name, value)` pairs. Typed controllers take their parameter struct, by
/// value or by reference.
pub trait RouteArgs<K: ParamsKind> {
    #[doc(hidden)]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a;
}

impl RouteArgs<Untyped> for ArgValues<'_> {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        Ok(self)
    }
}

impl RouteArgs<Untyped> for () {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError> {
        Ok(ArgValues::default())
    }
}

impl<T: RouteArg> RouteArgs<Untyped> for T {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        Ok(ArgValues {
            positional: vec![Box::new(self)],
            named: Vec::new(),
        })
    }
}

macro_rules! tuple_route_args {
    ($($name:ident),+) => {
        impl<$($name: RouteArg),+> RouteArgs<Untyped> for ($($name,)+) {
            #[allow(non_snake_case)]
            fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
            where
                Self: 'a,
            {
                let ($($name,)+) = self;
                Ok(ArgValues {
                    positional: vec![$(Box::new($name)),+],
                    named: Vec::new(),
                })
            }
        }
    };
}

tuple_route_args!(A, B);
tuple_route_args!(A, B, C);
tuple_route_args!(A, B, C, D);
tuple_route_args!(A, B, C, D, E);
tuple_route_args!(A, B, C, D, E, F);

fn named<'a, K: AsRef<str>, V: RouteArg + 'a>(pairs: impl IntoIterator<Item = (K, V)>) -> ArgValues<'a> {
    ArgValues {
        positional: Vec::new(),
        named: pairs
            .into_iter()
            .map(|(key, value)| (key.as_ref().to_owned(), Box::new(value) as Value<'a>))
            .collect(),
    }
}

impl<K: AsRef<str>, V: RouteArg, const N: usize> RouteArgs<Untyped> for [(K, V); N] {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        Ok(named(self))
    }
}

impl<K: AsRef<str>, V: RouteArg> RouteArgs<Untyped> for Vec<(K, V)> {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        Ok(named(self))
    }
}

impl<K: AsRef<str>, V: RouteArg> RouteArgs<Untyped> for &[(K, V)] {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        Ok(named(self.iter().map(|(key, value)| (key, value))))
    }
}

impl<K: AsRef<str>, V: RouteArg, const N: usize> RouteArgs<Untyped> for &[(K, V); N] {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        self.as_slice().into_values()
    }
}

impl<K: AsRef<str>, V: RouteArg> RouteArgs<Untyped> for &Vec<(K, V)> {
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        self.as_slice().into_values()
    }
}

impl<P: Serialize> RouteArgs<Typed<P>> for P
where
    Typed<P>: ParamsKind,
{
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        typed_values(&self)
    }
}

impl<P: Serialize> RouteArgs<Typed<P>> for &P
where
    Typed<P>: ParamsKind,
{
    #[inline]
    fn into_values<'a>(self) -> Result<ArgValues<'a>, UrlError>
    where
        Self: 'a,
    {
        typed_values(self)
    }
}

/// Serializes a parameter struct's fields into named values, leaving out
/// fields that serialize as `None`.
fn typed_values<P: Serialize>(params: &P) -> Result<ArgValues<'static>, UrlError> {
    let invalid = |reason: String| UrlError::InvalidParameter {
        name: type_name::<P>().to_owned(),
        reason,
    };
    let Json::Object(fields) = serde_json::to_value(params).map_err(|error| invalid(error.to_string()))? else {
        return Err(invalid(
            "route parameters must be a struct with named fields".to_owned(),
        ));
    };
    let mut values = Vec::with_capacity(fields.len());
    for (name, value) in fields {
        let value = match value {
            Json::Null => continue,
            Json::String(value) => value,
            Json::Bool(value) => value.to_string(),
            Json::Number(value) => value.to_string(),
            Json::Array(_) | Json::Object(_) => {
                return Err(invalid(format!(
                    "route parameter `{name}` must be a scalar, a string, a unit enum variant, or an option of one"
                )));
            }
        };
        values.push((name, value));
    }
    Ok(named(values))
}

/// Finds a struct's field names by deserializing it from nothing.
struct FieldNames;

/// Carries the field names out of [`FieldNames`], or `None` for a type that
/// isn't a struct with named fields.
#[derive(Debug)]
struct FieldsFound(Option<&'static [&'static str]>);

impl fmt::Display for FieldsFound {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("field names")
    }
}

impl std::error::Error for FieldsFound {}

impl de::Error for FieldsFound {
    #[inline]
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self(None)
    }
}

impl<'de> de::Deserializer<'de> for FieldNames {
    type Error = FieldsFound;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, FieldsFound> {
        Err(FieldsFound(None))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, FieldsFound> {
        Err(FieldsFound(Some(fields)))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        option unit unit_struct newtype_struct seq tuple tuple_struct map enum identifier ignored_any
    }
}

/// Finds the fields a struct can't be deserialized without: those that
/// aren't an `Option` and have no default.
///
/// It deserializes the struct from a map holding only the fields found
/// required so far, each with a placeholder value, until no field is missing.
/// Returns `None` when a placeholder doesn't fit a field's type.
fn required_fields<P: for<'de> Deserialize<'de>>() -> Option<Box<[&'static str]>> {
    let mut required = Vec::new();
    loop {
        match P::deserialize(Probe { present: &required }) {
            Ok(_) => return Some(required.into_boxed_slice()),
            Err(ProbeError::Missing(field)) if !required.contains(&field) => required.push(field),
            Err(_) => return None,
        }
    }
}

/// Why a [`Probe`] failed.
#[derive(Debug)]
enum ProbeError {
    /// The struct has no default for a field the map leaves out.
    Missing(&'static str),
    /// A placeholder doesn't fit a field's type.
    Other,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("probing a parameter struct")
    }
}

impl std::error::Error for ProbeError {}

impl de::Error for ProbeError {
    #[inline]
    fn custom<T: fmt::Display>(_: T) -> Self {
        Self::Other
    }

    #[inline]
    fn missing_field(field: &'static str) -> Self {
        Self::Missing(field)
    }
}

/// A map with a placeholder value for each field in `present`.
struct Probe<'p> {
    present: &'p [&'static str],
}

impl<'de> de::Deserializer<'de> for Probe<'_> {
    type Error = ProbeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ProbeError> {
        visitor.visit_map(ProbeMap {
            fields: self.present.iter(),
        })
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf
        option unit unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier ignored_any
    }
}

struct ProbeMap<'p> {
    fields: std::slice::Iter<'p, &'static str>,
}

impl<'de> de::MapAccess<'de> for ProbeMap<'_> {
    type Error = ProbeError;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, ProbeError> {
        self.fields
            .next()
            .map(|&field| seed.deserialize(de::value::StrDeserializer::new(field)))
            .transpose()
    }

    fn next_value_seed<V: de::DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, ProbeError> {
        seed.deserialize(Placeholder)
    }
}

/// A value any scalar field accepts: zero, `false`, or the text `"0"`.
struct Placeholder;

/// Answers each integer hint with zero, which every integer type accepts.
macro_rules! zero_placeholders {
    ($($method:ident)*) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ProbeError> {
                visitor.visit_u64(0)
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for Placeholder {
    type Error = ProbeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ProbeError> {
        visitor.visit_str("0")
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ProbeError> {
        visitor.visit_bool(false)
    }

    zero_placeholders! {
        deserialize_i8 deserialize_i16 deserialize_i32 deserialize_i64 deserialize_i128
        deserialize_u8 deserialize_u16 deserialize_u32 deserialize_u64 deserialize_u128
    }

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ProbeError> {
        visitor.visit_f64(0.0)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ProbeError> {
        visitor.visit_f64(0.0)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, ProbeError> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, _: &'static str, visitor: V) -> Result<V::Value, ProbeError> {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        char str string bytes byte_buf
        unit unit_struct seq tuple tuple_struct map struct enum identifier ignored_any
    }
}
