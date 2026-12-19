//! Decoding input while collecting every error.
//!
//! serde stops at a value's first failure, so a plain decode reports one
//! problem and nothing after it. Input instead decodes into a *partial* value
//! that never fails: each type's [`Decode::Partial`] records a missing value,
//! a value that didn't fit, or the decoded value, and [`Decode::finish`] turns
//! it into the type, recording an error for every problem it finds.
//!
//! Leaves (scalars and other self-contained types) decode as [`Captured`],
//! which asks the deserializer for a newtype struct named `LEAF`. Kavi's
//! form and JSON decoders recognize the name: they decode the leaf, and when
//! it fails they record the located failure through `catch` and let the
//! leaf carry it, so decoding goes on. The JSON decoder reads a leaf's bytes
//! whole first, so a value that fails part way through never leaves the
//! parser inside it. Lists, maps, options, and structs decode with visitors
//! that accept every shape and consume a value of the wrong shape whole.
//!
//! Other deserializers see ordinary newtype structs. They decode the same
//! way, without precise locations for failures inside leaves.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
    future::Future,
    hash::{BuildHasher, Hash},
    marker::PhantomData,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::{
        NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64,
        NonZeroU128,
    },
    pin::Pin,
};

use serde::de::{
    self, DeserializeOwned, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
    value::{MapAccessDeserializer, SeqAccessDeserializer},
};

use super::{
    error::{DeError, Expect, InvalidInput, Problem},
    upload::UploadedFile,
};
use crate::{
    Error,
    http::Request,
    validation::message::{Message, humanize},
};

/// The newtype name a [`Captured`] leaf asks its deserializer for.
pub(crate) const LEAF: &str = "$kavi::Leaf";

/// The newtype name a list, map, or struct partial asks its deserializer for.
pub(crate) const SHAPE: &str = "$kavi::Shape";

thread_local! {
    /// The located failure of the leaf or shape a Kavi decoder just caught.
    static CAUGHT: RefCell<Option<DeError>> = const { RefCell::new(None) };
}

/// Hands the failure a decoder caught to the partial value being decoded.
pub(crate) fn catch(error: DeError) {
    CAUGHT.set(Some(error));
}

/// Takes the failure a decoder caught, if the last failure came from one.
fn caught() -> Option<DeError> {
    CAUGHT.take()
}

/// Forgets any failure left from an earlier decode.
pub(crate) fn reset() {
    CAUGHT.set(None);
}

/// A boxed future for [`Decode::check`].
pub type CheckFuture<'a> = Pin<Box<dyn Future<Output = Result<(), Error>> + 'a>>;

/// A type that input can be decoded into while every error is collected.
///
/// It's implemented for the scalar types, `String`, [`UploadedFile`], the
/// jiff date and time types, the `std::net` addresses, `Option`, `Box`,
/// `Vec`, sets, maps with `String` keys, [`Sometimes`](super::Sometimes), and
/// every `#[derive(Input)]` struct, and `uuid::Uuid` with the `uuid` feature.
/// `#[derive(InputField)]` implements it for
/// an application's own enums and one-field structs, and a field marked
/// `#[input(leaf)]` decodes any `Deserialize` type without it.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be a field of an `Input` struct",
    label = "`{Self}` isn't an input field type",
    note = "derive `Input` for a nested struct, derive `InputField` for an enum or a one-field struct, or mark the field `#[input(leaf)]` to decode it through its own `Deserialize`"
)]
pub trait Decode: Sized {
    /// What the type decodes as while errors are collected. It never fails.
    type Partial: Partial;

    /// Whether a value of the type, or any value inside it, has `check` hooks.
    const CHECKS: bool = false;

    /// Converts the partial value, recording an error for every problem.
    ///
    /// Returns `None` when the value has errors.
    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self>;

    /// Runs the declared rules again on a value built in code.
    #[inline]
    fn revalidate(&self, field: &mut Finish<'_>) {
        let _ = field;
    }

    /// Runs the `check` hooks of this value and of the values inside it,
    /// innermost first, with errors reported under `path`.
    #[inline]
    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        let _ = (request, path);
        Box::pin(async { Ok(()) })
    }
}

/// A partial value: decoded from any input without failing, and missing by default.
pub trait Partial: for<'de> de::Deserialize<'de> + Default {
    /// Returns whether the input left the value out.
    fn is_missing(&self) -> bool;
}

/// Where a partial value is being finished, and the errors found so far.
///
/// Generated code passes one down through every field and item. Messages
/// name the field by its label when it has one, and by its path in words
/// otherwise.
pub struct Finish<'a> {
    path: String,
    errors: &'a mut InvalidInput,
    label: Option<&'static str>,
    invalid: Option<&'static str>,
    index: Option<usize>,
}

impl<'a> Finish<'a> {
    /// Starts at the root of the input.
    pub fn root(errors: &'a mut InvalidInput) -> Self {
        Self {
            path: String::new(),
            errors,
            label: None,
            invalid: None,
            index: None,
        }
    }

    /// Moves to the struct field named `name` in the input.
    pub fn field(&mut self, name: &str, label: Option<&'static str>, invalid: Option<&'static str>) -> Finish<'_> {
        Finish {
            path: join(&self.path, name),
            errors: self.errors,
            label,
            invalid,
            index: None,
        }
    }

    /// Moves to a field, recording its errors in `errors` instead.
    ///
    /// A lenient field drops these errors and falls back to its default.
    pub fn field_into<'b>(
        &self,
        errors: &'b mut InvalidInput,
        name: &str,
        label: Option<&'static str>,
        invalid: Option<&'static str>,
    ) -> Finish<'b> {
        Finish {
            path: join(&self.path, name),
            errors,
            label,
            invalid,
            index: None,
        }
    }

    /// Moves to a list item or map value, which keeps the field's label and messages.
    pub fn item(&mut self, key: &dyn fmt::Display, index: Option<usize>) -> Finish<'_> {
        Finish {
            path: join(&self.path, &key.to_string()),
            errors: self.errors,
            label: self.label,
            invalid: self.invalid,
            index,
        }
    }

    /// Returns the path of the value being finished, such as `items.2.sku`.
    #[inline]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns how the value is named in messages: its label, or its path in words.
    pub fn attribute(&self) -> String {
        self.label.map_or_else(|| humanize(&self.path), str::to_owned)
    }

    /// Stays at this value, recording messages in `errors` instead.
    pub fn detached<'b>(&self, errors: &'b mut InvalidInput) -> Finish<'b> {
        Finish {
            path: self.path.clone(),
            errors,
            label: self.label,
            invalid: self.invalid,
            index: self.index,
        }
    }

    /// Records messages found elsewhere, such as a lenient field's.
    #[inline]
    pub fn extend(&mut self, errors: InvalidInput) {
        self.errors.absorb(errors);
    }

    /// Records a message for the value being finished.
    pub fn reject(&mut self, message: &Message) {
        let rendered = message.render_at(&self.attribute(), self.index);
        self.errors.record(self.path.clone(), rendered);
    }

    /// Records that the value is required and missing.
    pub fn required(&mut self) {
        self.reject(&Problem::Required.message());
    }

    /// Records a value that didn't decode.
    pub fn failed(&mut self, failure: Failure) {
        match failure.0 {
            FailureKind::De(error) => {
                let path = error.path_under(&self.path);
                let here = path == self.path;
                let mut message = error.problem().message();
                if here
                    && error.problem().is_type_mismatch()
                    && let Some(invalid) = self.invalid
                {
                    message = message.retemplate(invalid);
                }
                let attribute = if here { self.attribute() } else { humanize(&path) };
                let index = if here { self.index } else { None };
                self.errors.record(path, message.render_at(&attribute, index));
            }
            FailureKind::Text(_) => {
                let message = Message::new(self.invalid.unwrap_or("The :attribute field is invalid."));
                self.reject(&message);
            }
        }
    }
}

/// Joins a path and a field name.
pub fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

/// Why a value didn't decode.
#[derive(Clone, Debug)]
pub struct Failure(FailureKind);

#[derive(Clone, Debug)]
enum FailureKind {
    /// A failure a Kavi decoder classified, or a shape mismatch.
    De(DeError),
    /// A failure from another deserializer, known only by its text.
    Text(#[allow(dead_code)] String),
}

impl Failure {
    fn problem(problem: Problem) -> Self {
        Self(FailureKind::De(DeError::unlocated(problem, None)))
    }

    /// The failure a decoder caught, or the error's text when none did.
    fn from_error(error: &impl fmt::Display) -> Self {
        match caught() {
            Some(error) => Self(FailureKind::De(error)),
            None => Self(FailureKind::Text(error.to_string())),
        }
    }
}

/// How a leaf is read from its deserializer.
pub trait Read<T> {
    /// Reads the value.
    ///
    /// # Errors
    /// Returns the deserializer's error when the value doesn't fit.
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<T, D::Error>;
}

/// Reads a leaf through its own `Deserialize`.
#[derive(Debug)]
pub struct Deserialized;

impl<T: DeserializeOwned> Read<T> for Deserialized {
    #[inline]
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
        T::deserialize(deserializer)
    }
}

/// A leaf value: missing, decoded, or failed.
pub struct Captured<T, R = Deserialized> {
    state: Leaf<T>,
    read: PhantomData<fn() -> R>,
}

enum Leaf<T> {
    Missing,
    Value(T),
    Failed(Failure),
}

impl<T, R> Captured<T, R> {
    fn new(state: Leaf<T>) -> Self {
        Self {
            state,
            read: PhantomData,
        }
    }

    /// Finishes a required leaf.
    pub fn finish(self, field: &mut Finish<'_>) -> Option<T> {
        match self.state {
            Leaf::Value(value) => Some(value),
            Leaf::Missing => {
                field.required();
                None
            }
            Leaf::Failed(failure) => {
                field.failed(failure);
                None
            }
        }
    }

    /// Finishes a leaf decoded through its own `Deserialize`, which decides
    /// what a missing value means: `None` for an `Option`, an error otherwise.
    pub fn finish_any(self, field: &mut Finish<'_>) -> Option<T>
    where
        T: DeserializeOwned,
    {
        match self.state {
            Leaf::Missing => match T::deserialize(de::value::UnitDeserializer::<de::value::Error>::new()) {
                Ok(value) => Some(value),
                Err(_) => {
                    field.required();
                    None
                }
            },
            state => Self::new(state).finish(field),
        }
    }
}

impl<T, R> Default for Captured<T, R> {
    #[inline]
    fn default() -> Self {
        Self::new(Leaf::Missing)
    }
}

impl<T, R> fmt::Debug for Captured<T, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.state {
            Leaf::Missing => "Captured::Missing",
            Leaf::Value(_) => "Captured::Value",
            Leaf::Failed(_) => "Captured::Failed",
        })
    }
}

impl<'de, T, R: Read<T>> de::Deserialize<'de> for Captured<T, R> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_newtype_struct(LEAF, LeafVisitor(PhantomData))
    }
}

impl<T, R: Read<T>> Partial for Captured<T, R> {
    #[inline]
    fn is_missing(&self) -> bool {
        matches!(self.state, Leaf::Missing)
    }
}

struct LeafVisitor<T, R>(PhantomData<fn() -> (T, R)>);

impl<T, R: Read<T>> LeafVisitor<T, R> {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Captured<T, R> {
        Captured::new(match R::read(deserializer) {
            Ok(value) => {
                // A reader may recover from a failure it caught, which then
                // belongs to no field.
                reset();
                Leaf::Value(value)
            }
            Err(error) => Leaf::Failed(Failure::from_error(&error)),
        })
    }
}

macro_rules! revisit {
    ($($method:ident($ty:ty) => $de:ident;)*) => {$(
        fn $method<E: de::Error>(self, value: $ty) -> Result<Self::Value, E> {
            Ok(Self::read(de::value::$de::<de::value::Error>::new(value)))
        }
    )*};
}

// Deserializers that serve newtype structs through `deserialize_any` hand
// the value itself to the visitor, so it's read again through a value
// deserializer.
impl<'de, T, R: Read<T>> Visitor<'de> for LeafVisitor<T, R> {
    type Value = Captured<T, R>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a value")
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        Ok(Self::read(deserializer))
    }

    revisit! {
        visit_bool(bool) => BoolDeserializer;
        visit_i64(i64) => I64Deserializer;
        visit_i128(i128) => I128Deserializer;
        visit_u64(u64) => U64Deserializer;
        visit_u128(u128) => U128Deserializer;
        visit_f64(f64) => F64Deserializer;
        visit_char(char) => CharDeserializer;
        visit_string(String) => StringDeserializer;
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Self::read(de::value::StrDeserializer::<de::value::Error>::new(value)))
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        Ok(Self::read(de::value::BytesDeserializer::<de::value::Error>::new(value)))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(Self::read(de::value::UnitDeserializer::<de::value::Error>::new()))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        Ok(Self::read(deserializer))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        Ok(Self::read(SeqAccessDeserializer::new(seq)))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        Ok(Self::read(MapAccessDeserializer::new(map)))
    }
}

/// Decodes a list, map, or struct partial through its total visitor.
///
/// A failure a Kavi decoder caught becomes the partial's failure. Any other
/// error, such as malformed JSON, ends the decode.
fn shape<'de, D: Deserializer<'de>, V: Visitor<'de>>(
    deserializer: D,
    visitor: V,
    failed: fn(Failure) -> V::Value,
) -> Result<V::Value, D::Error> {
    deserializer.deserialize_newtype_struct(SHAPE, ShapeVisitor { visitor, failed })
}

struct ShapeVisitor<V, F> {
    visitor: V,
    failed: F,
}

macro_rules! delegate {
    ($($method:ident($ty:ty);)*) => {$(
        fn $method<E: de::Error>(self, value: $ty) -> Result<Self::Value, E> {
            self.visitor.$method(value)
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for ShapeVisitor<V, fn(Failure) -> V::Value> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.visitor.expecting(formatter)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        let failed = self.failed;
        match deserializer.deserialize_any(self.visitor) {
            Ok(value) => Ok(value),
            Err(error) => match caught() {
                Some(caught) => Ok(failed(Failure(FailureKind::De(caught)))),
                None => Err(error),
            },
        }
    }

    delegate! {
        visit_bool(bool);
        visit_i64(i64);
        visit_i128(i128);
        visit_u64(u64);
        visit_u128(u128);
        visit_f64(f64);
        visit_char(char);
        visit_str(&str);
        visit_string(String);
        visit_bytes(&[u8]);
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        self.visitor.visit_unit()
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.visitor.visit_none()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.visitor.visit_some(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        self.visitor.visit_seq(seq)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        self.visitor.visit_map(map)
    }
}

/// The outcome of decoding a list, map, or struct.
enum Shape<T> {
    Missing,
    Null,
    Failed(Failure),
    Value(T),
}

macro_rules! wrong_shape {
    ($expect:ident: $($method:ident($ty:ty);)*) => {$(
        fn $method<E: de::Error>(self, _: $ty) -> Result<Self::Value, E> {
            Ok(<Self::Value>::wrong(Expect::$expect))
        }
    )*};
}

macro_rules! total_visitor {
    ($expect:ident) => {
        wrong_shape! { $expect:
            visit_bool(bool);
            visit_i64(i64);
            visit_i128(i128);
            visit_u64(u64);
            visit_u128(u128);
            visit_f64(f64);
            visit_char(char);
            visit_str(&str);
            visit_string(String);
            visit_bytes(&[u8]);
        }

        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(<Self::Value>::null())
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(<Self::Value>::null())
        }

        fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_any(self)
        }
    };
}

/// Consumes the rest of a list of the wrong shape.
fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

/// Consumes the rest of a map of the wrong shape.
fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

// --- Lists ---

/// The partial value of a list: every item decoded on its own.
pub struct ListPartial<P>(Shape<Vec<P>>);

impl<P> ListPartial<P> {
    fn wrong(expect: Expect) -> Self {
        Self(Shape::Failed(Failure::problem(Problem::Mismatch(Some(expect)))))
    }

    fn null() -> Self {
        Self(Shape::Null)
    }

    /// Finishes every item with `finish`, recording errors under each index.
    fn finish_items<T>(
        self,
        field: &mut Finish<'_>,
        finish: impl Fn(P, &mut Finish<'_>) -> Option<T>,
    ) -> Option<Vec<T>> {
        match self.0 {
            Shape::Value(items) => {
                let mut out = Vec::with_capacity(items.len());
                let mut ok = true;
                for (index, item) in items.into_iter().enumerate() {
                    match finish(item, &mut field.item(&index, Some(index))) {
                        Some(value) if ok => out.push(value),
                        Some(_) => {}
                        None => ok = false,
                    }
                }
                ok.then_some(out)
            }
            Shape::Missing | Shape::Null => {
                field.required();
                None
            }
            Shape::Failed(failure) => {
                field.failed(failure);
                None
            }
        }
    }
}

impl<P> Default for ListPartial<P> {
    #[inline]
    fn default() -> Self {
        Self(Shape::Missing)
    }
}

impl<'de, P: Partial> de::Deserialize<'de> for ListPartial<P> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        shape(deserializer, ListVisitor(PhantomData), |failure| {
            Self(Shape::Failed(failure))
        })
    }
}

impl<P: Partial> Partial for ListPartial<P> {
    #[inline]
    fn is_missing(&self) -> bool {
        matches!(self.0, Shape::Missing)
    }
}

struct ListVisitor<P>(PhantomData<fn() -> P>);

impl<'de, P: Partial> Visitor<'de> for ListVisitor<P> {
    type Value = ListPartial<P>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a list")
    }

    total_visitor!(List);

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(256));
        while let Some(item) = seq.next_element::<P>()? {
            items.push(item);
        }
        Ok(ListPartial(Shape::Value(items)))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        drain_map(map)?;
        Ok(ListPartial::wrong(Expect::List))
    }
}

// --- Maps ---

/// The partial value of a map with text keys: every value decoded on its own.
pub struct MapPartial<P>(Shape<Vec<(String, P)>>);

impl<P> MapPartial<P> {
    fn wrong(expect: Expect) -> Self {
        Self(Shape::Failed(Failure::problem(Problem::Mismatch(Some(expect)))))
    }

    fn null() -> Self {
        Self(Shape::Null)
    }

    fn finish_entries<T>(
        self,
        field: &mut Finish<'_>,
        finish: impl Fn(P, &mut Finish<'_>) -> Option<T>,
    ) -> Option<Vec<(String, T)>> {
        match self.0 {
            Shape::Value(entries) => {
                let mut out = Vec::with_capacity(entries.len());
                let mut ok = true;
                for (key, value) in entries {
                    match finish(value, &mut field.item(&key, None)) {
                        Some(value) if ok => out.push((key, value)),
                        Some(_) => {}
                        None => ok = false,
                    }
                }
                ok.then_some(out)
            }
            Shape::Missing | Shape::Null => {
                field.required();
                None
            }
            Shape::Failed(failure) => {
                field.failed(failure);
                None
            }
        }
    }
}

impl<P> Default for MapPartial<P> {
    #[inline]
    fn default() -> Self {
        Self(Shape::Missing)
    }
}

impl<'de, P: Partial> de::Deserialize<'de> for MapPartial<P> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        shape(deserializer, MapVisitor(PhantomData), |failure| {
            Self(Shape::Failed(failure))
        })
    }
}

impl<P: Partial> Partial for MapPartial<P> {
    #[inline]
    fn is_missing(&self) -> bool {
        matches!(self.0, Shape::Missing)
    }
}

struct MapVisitor<P>(PhantomData<fn() -> P>);

impl<'de, P: Partial> Visitor<'de> for MapVisitor<P> {
    type Value = MapPartial<P>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object")
    }

    total_visitor!(Object);

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value::<P>()?;
            entries.push((key, value));
        }
        Ok(MapPartial(Shape::Value(entries)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        drain_seq(seq)?;
        Ok(MapPartial::wrong(Expect::Object))
    }
}

// --- Structs ---

/// The fields of an input struct while it decodes, written by `#[derive(Input)]`.
pub trait Fields: Default {
    /// Decodes the value of the field the input names `key` into its partial.
    ///
    /// A key the struct doesn't declare is read and ignored, or recorded for
    /// a struct that denies unknown fields.
    ///
    /// # Errors
    /// Returns only the deserializer's own errors, such as malformed JSON.
    fn field<'de, A: MapAccess<'de>>(&mut self, key: String, map: &mut A) -> Result<(), A::Error>;
}

/// The partial value of an input struct.
pub struct StructPartial<F>(Shape<F>);

impl<F> StructPartial<F> {
    fn wrong(expect: Expect) -> Self {
        Self(Shape::Failed(Failure::problem(Problem::Mismatch(Some(expect)))))
    }

    fn null() -> Self {
        Self(Shape::Null)
    }

    /// Returns the decoded fields, or records why there are none.
    pub fn fields(self, field: &mut Finish<'_>) -> Option<F> {
        match self.0 {
            Shape::Value(fields) => Some(fields),
            Shape::Missing | Shape::Null => {
                field.required();
                None
            }
            Shape::Failed(failure) => {
                field.failed(failure);
                None
            }
        }
    }
}

impl<F> Default for StructPartial<F> {
    #[inline]
    fn default() -> Self {
        Self(Shape::Missing)
    }
}

impl<'de, F: Fields> de::Deserialize<'de> for StructPartial<F> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        shape(deserializer, StructVisitor(PhantomData), |failure| {
            Self(Shape::Failed(failure))
        })
    }
}

impl<F: Fields> Partial for StructPartial<F> {
    #[inline]
    fn is_missing(&self) -> bool {
        matches!(self.0, Shape::Missing)
    }
}

struct StructVisitor<F>(PhantomData<fn() -> F>);

impl<'de, F: Fields> Visitor<'de> for StructVisitor<F> {
    type Value = StructPartial<F>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an object")
    }

    total_visitor!(Object);

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut fields = F::default();
        while let Some(key) = map.next_key::<String>()? {
            fields.field(key, &mut map)?;
        }
        Ok(StructPartial(Shape::Value(fields)))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        drain_seq(seq)?;
        Ok(StructPartial::wrong(Expect::Object))
    }
}

// --- Options ---

/// The partial value of an `Option`: missing, null, or the inner partial.
pub struct OptionPartial<P>(Option<Option<P>>);

impl<P> Default for OptionPartial<P> {
    #[inline]
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, P: Partial> de::Deserialize<'de> for OptionPartial<P> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_option(OptionVisitor(PhantomData))
    }
}

impl<P: Partial> Partial for OptionPartial<P> {
    #[inline]
    fn is_missing(&self) -> bool {
        self.0.is_none()
    }
}

struct OptionVisitor<P>(PhantomData<fn() -> P>);

impl<'de, P: Partial> Visitor<'de> for OptionVisitor<P> {
    type Value = OptionPartial<P>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an optional value")
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(OptionPartial(Some(None)))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(OptionPartial(Some(None)))
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        P::deserialize(deserializer).map(|partial| OptionPartial(Some(Some(partial))))
    }
}

impl<T: Decode> Decode for Option<T> {
    type Partial = OptionPartial<T::Partial>;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        match partial.0 {
            None | Some(None) => Some(None),
            Some(Some(inner)) => T::finish(inner, field).map(Some),
        }
    }

    fn revalidate(&self, field: &mut Finish<'_>) {
        if let Some(value) = self {
            value.revalidate(field);
        }
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        match self {
            Some(value) if T::CHECKS => value.check(request, path),
            _ => Box::pin(async { Ok(()) }),
        }
    }
}

// --- Sometimes ---

/// The partial value of a [`Sometimes`](super::Sometimes): left out, or sent.
pub struct SometimesPartial<P>(Option<P>);

impl<P> Default for SometimesPartial<P> {
    #[inline]
    fn default() -> Self {
        Self(None)
    }
}

impl<'de, P: Partial> de::Deserialize<'de> for SometimesPartial<P> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        P::deserialize(deserializer).map(|partial| Self(Some(partial)))
    }
}

impl<P: Partial> Partial for SometimesPartial<P> {
    #[inline]
    fn is_missing(&self) -> bool {
        self.0.is_none()
    }
}

impl<T: Decode> Decode for super::Sometimes<T> {
    type Partial = SometimesPartial<T::Partial>;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        match partial.0 {
            None => Some(Self::Missing),
            Some(inner) => T::finish(inner, field).map(Self::Present),
        }
    }

    fn revalidate(&self, field: &mut Finish<'_>) {
        if let Self::Present(value) = self {
            value.revalidate(field);
        }
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        match self {
            Self::Present(value) if T::CHECKS => value.check(request, path),
            _ => Box::pin(async { Ok(()) }),
        }
    }
}

// --- Containers ---

impl<T: Decode> Decode for Box<T> {
    type Partial = T::Partial;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        T::finish(partial, field).map(Box::new)
    }

    fn revalidate(&self, field: &mut Finish<'_>) {
        (**self).revalidate(field);
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        (**self).check(request, path)
    }
}

/// Runs the hooks of every item, with errors under each item's path.
fn check_items<'a, T: Decode + 'a>(
    items: impl Iterator<Item = (String, &'a T)> + 'a,
    request: &'a Request,
    path: &'a str,
) -> CheckFuture<'a> {
    Box::pin(async move {
        if !T::CHECKS {
            return Ok(());
        }
        for (key, item) in items {
            let path = join(path, &key);
            item.check(request, &path).await?;
        }
        Ok(())
    })
}

impl<T: Decode> Decode for Vec<T> {
    type Partial = ListPartial<T::Partial>;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        partial.finish_items(field, T::finish)
    }

    fn revalidate(&self, field: &mut Finish<'_>) {
        for (index, item) in self.iter().enumerate() {
            item.revalidate(&mut field.item(&index, Some(index)));
        }
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        check_items(
            self.iter().enumerate().map(|(index, item)| (index.to_string(), item)),
            request,
            path,
        )
    }
}

impl<T: Decode + Eq + Hash, S: BuildHasher + Default> Decode for HashSet<T, S> {
    type Partial = ListPartial<T::Partial>;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        partial
            .finish_items(field, T::finish)
            .map(|items| items.into_iter().collect())
    }

    // A set has no order the input gave it, so items are named by their
    // position as the set iterates them.
    fn revalidate(&self, field: &mut Finish<'_>) {
        for (index, item) in self.iter().enumerate() {
            item.revalidate(&mut field.item(&index, Some(index)));
        }
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        check_items(
            self.iter().enumerate().map(|(index, item)| (index.to_string(), item)),
            request,
            path,
        )
    }
}

impl<T: Decode + Ord> Decode for BTreeSet<T> {
    type Partial = ListPartial<T::Partial>;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        partial
            .finish_items(field, T::finish)
            .map(|items| items.into_iter().collect())
    }

    // A set has no order the input gave it, so items are named by their
    // position as the set iterates them.
    fn revalidate(&self, field: &mut Finish<'_>) {
        for (index, item) in self.iter().enumerate() {
            item.revalidate(&mut field.item(&index, Some(index)));
        }
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        check_items(
            self.iter().enumerate().map(|(index, item)| (index.to_string(), item)),
            request,
            path,
        )
    }
}

impl<T: Decode, S: BuildHasher + Default> Decode for HashMap<String, T, S> {
    type Partial = MapPartial<T::Partial>;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        partial
            .finish_entries(field, T::finish)
            .map(|entries| entries.into_iter().collect())
    }

    fn revalidate(&self, field: &mut Finish<'_>) {
        for (key, value) in self {
            value.revalidate(&mut field.item(key, None));
        }
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        check_items(self.iter().map(|(key, value)| (key.clone(), value)), request, path)
    }
}

impl<T: Decode> Decode for BTreeMap<String, T> {
    type Partial = MapPartial<T::Partial>;

    const CHECKS: bool = T::CHECKS;

    fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
        partial
            .finish_entries(field, T::finish)
            .map(|entries| entries.into_iter().collect())
    }

    fn revalidate(&self, field: &mut Finish<'_>) {
        for (key, value) in self {
            value.revalidate(&mut field.item(key, None));
        }
    }

    fn check<'a>(&'a self, request: &'a Request, path: &'a str) -> CheckFuture<'a> {
        check_items(self.iter().map(|(key, value)| (key.clone(), value)), request, path)
    }
}

// --- Leaves ---

macro_rules! leaves {
    ($($ty:ty),* $(,)?) => {$(
        impl Decode for $ty {
            type Partial = Captured<$ty>;

            #[inline]
            fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
                partial.finish(field)
            }
        }
    )*};
}

leaves! {
    bool, char, String,
    i8, i16, i32, i64, i128, isize,
    u8, u16, u32, u64, u128, usize,
    f32, f64,
    UploadedFile,
}

// Leaves parsed from text, whose failures name what the text must be.
macro_rules! described_leaves {
    ($($ty:ty => $template:literal),* $(,)?) => {$(
        impl Decode for $ty {
            type Partial = Captured<$ty>;

            #[inline]
            fn finish(partial: Self::Partial, field: &mut Finish<'_>) -> Option<Self> {
                let invalid = field.invalid.replace(field.invalid.unwrap_or($template));
                let value = partial.finish(field);
                field.invalid = invalid;
                value
            }
        }
    )*};
}

described_leaves! {
    NonZeroI8 => "The :attribute field must be a non-zero integer.",
    NonZeroI16 => "The :attribute field must be a non-zero integer.",
    NonZeroI32 => "The :attribute field must be a non-zero integer.",
    NonZeroI64 => "The :attribute field must be a non-zero integer.",
    NonZeroI128 => "The :attribute field must be a non-zero integer.",
    NonZeroU8 => "The :attribute field must be a positive integer.",
    NonZeroU16 => "The :attribute field must be a positive integer.",
    NonZeroU32 => "The :attribute field must be a positive integer.",
    NonZeroU64 => "The :attribute field must be a positive integer.",
    NonZeroU128 => "The :attribute field must be a positive integer.",
    IpAddr => "The :attribute field must be a valid IP address.",
    Ipv4Addr => "The :attribute field must be a valid IPv4 address.",
    Ipv6Addr => "The :attribute field must be a valid IPv6 address.",
    SocketAddr => "The :attribute field must be a valid socket address.",
    jiff::civil::Date => "The :attribute field must be a valid date.",
    jiff::civil::Time => "The :attribute field must be a valid time.",
    jiff::civil::DateTime => "The :attribute field must be a valid date and time.",
    jiff::Timestamp => "The :attribute field must be a valid timestamp.",
    jiff::ZonedDateTime => "The :attribute field must be a valid date and time with a time zone.",
    jiff::Span => "The :attribute field must be a valid duration.",
    jiff::SignedDuration => "The :attribute field must be a valid duration.",
}

#[cfg(feature = "uuid")]
described_leaves! {
    uuid::Uuid => "The :attribute field must be a valid UUID.",
}

/// Wraps a decoder's deserializer for one leaf or shape, so that a failure
/// inside it is handed to the partial value through `catch`.
///
/// Only the outermost call is wrapped: a leaf calls one method on it, and
/// that method's error is the leaf's failure.
pub(crate) struct Catch<D, F> {
    inner: D,
    on_error: F,
}

impl<D, F> Catch<D, F> {
    pub(crate) fn new(inner: D, on_error: F) -> Self {
        Self { inner, on_error }
    }
}

macro_rules! forward_catch {
    ($($method:ident($($arg:ident: $ty:ty),*);)*) => {$(
        fn $method<V: Visitor<'de>>(self, $($arg: $ty,)* visitor: V) -> Result<V::Value, D::Error> {
            let Self { inner, on_error } = self;
            inner.$method($($arg,)* visitor).inspect_err(|error| on_error(error))
        }
    )*};
}

impl<'de, D: Deserializer<'de>, F: FnOnce(&D::Error)> Deserializer<'de> for Catch<D, F> {
    type Error = D::Error;

    forward_catch! {
        deserialize_any();
        deserialize_bool();
        deserialize_i8();
        deserialize_i16();
        deserialize_i32();
        deserialize_i64();
        deserialize_i128();
        deserialize_u8();
        deserialize_u16();
        deserialize_u32();
        deserialize_u64();
        deserialize_u128();
        deserialize_f32();
        deserialize_f64();
        deserialize_char();
        deserialize_str();
        deserialize_string();
        deserialize_bytes();
        deserialize_byte_buf();
        deserialize_option();
        deserialize_unit();
        deserialize_unit_struct(name: &'static str);
        deserialize_newtype_struct(name: &'static str);
        deserialize_seq();
        deserialize_tuple(length: usize);
        deserialize_tuple_struct(name: &'static str, length: usize);
        deserialize_map();
        deserialize_struct(name: &'static str, fields: &'static [&'static str]);
        deserialize_enum(name: &'static str, variants: &'static [&'static str]);
        deserialize_identifier();
        deserialize_ignored_any();
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

/// Decodes a struct or list from the input root and finishes it.
///
/// # Errors
/// Returns every error found.
pub fn finish_root<T: Decode>(partial: T::Partial) -> Result<T, InvalidInput> {
    let mut errors = InvalidInput::new();
    let value = T::finish(partial, &mut Finish::root(&mut errors));
    match value {
        Some(value) if errors.is_empty() => Ok(value),
        _ => Err(errors),
    }
}

/// Support for the code `#[derive(Input)]` writes, exported as
/// `kavi::__private::decode`.
pub(crate) mod generated {
    use serde::de::{IgnoredAny, MapAccess};

    use super::{Decode, Finish, Partial};
    pub use super::{finish_root, join};
    pub use crate::http::input::InvalidInput;
    use crate::{Error, validation::message::Message};

    /// Decodes the value of a known field.
    #[inline]
    pub fn next_value<'de, A: MapAccess<'de>, P: Partial>(map: &mut A) -> Result<P, A::Error> {
        map.next_value::<P>()
    }

    /// Reads and ignores the value of an unknown field.
    #[inline]
    pub fn skip_value<'de, A: MapAccess<'de>>(map: &mut A) -> Result<(), A::Error> {
        map.next_value::<IgnoredAny>().map(drop)
    }

    /// Records a field a struct that denies unknown fields doesn't declare.
    pub fn unknown_field(field: &mut Finish<'_>, key: &str) {
        let mut slot = field.field(key, None, None);
        slot.reject(&Message::new("The :attribute field is not allowed."));
    }

    /// What a field is when the input leaves it out, if it may be left out.
    pub fn fallback<T: Decode>() -> Option<T> {
        let mut scratch = InvalidInput::new();
        let value = T::finish(T::Partial::default(), &mut Finish::root(&mut scratch));
        value.filter(|_| scratch.is_empty())
    }

    /// Reports field errors from a nested value's hook under its path.
    pub fn nest(result: Result<(), Error>, path: &str) -> Result<(), Error> {
        match result {
            Err(error) if !path.is_empty() => match error.downcast_ref::<InvalidInput>() {
                Some(errors) => Err(errors.clone().nested(path).into()),
                None => Err(error),
            },
            other => other,
        }
    }
}
