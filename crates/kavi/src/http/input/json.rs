//! Decodes JSON directly into a type, applying text transforms and recording where failures happen.
//!
//! `serde_json` reads the bytes in one pass. Thin wrappers around its
//! deserializer, visitors, and accessors track the path of the value being
//! read and run text transforms on strings as they pass. Failures raised by
//! the type's own visitors (a missing field, a wrong type) are classified with
//! [`DeError`] and carried out through `serde_json` beside its error, while
//! `serde_json`'s own errors pass through untouched, so a syntax error still
//! reads as one.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    fmt,
};

use serde::de::{
    self, DeserializeSeed, EnumAccess, IntoDeserializer, MapAccess, SeqAccess, VariantAccess, Visitor,
    value::{MapAccessDeserializer, SeqAccessDeserializer},
};

use serde_json::value::RawValue;

use super::{
    InvalidInput,
    decode::{self, Catch, Decode},
    error::{DeError, Expect, Problem},
    path::Chain,
    transform::Transforms,
    upload,
};

/// Why a JSON body didn't decode.
pub(crate) enum Failure {
    /// Values didn't fit their types or rules.
    Field(InvalidInput),
    /// The bytes aren't JSON.
    Syntax(serde_json::Error),
}

/// Decodes `T` from a JSON document, collecting every error.
pub(crate) fn decode<T: Decode>(bytes: &[u8], transforms: Transforms) -> Result<T, Failure> {
    let track = Track {
        transforms,
        stash: RefCell::new(None),
        failed_at: RefCell::new(None),
    };
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let chain = Chain::Root;
    decode::reset();
    let partial = <T::Partial as de::Deserialize>::deserialize(Tracked {
        inner: &mut deserializer,
        chain: &chain,
        track: &track,
    })
    .and_then(|value| deserializer.end().map(|()| value));
    let partial = partial.map_err(|error| {
        if error.is_data() {
            Failure::Field(track.classify(&chain, &error).into_invalid())
        } else {
            Failure::Syntax(error)
        }
    })?;
    decode::finish_root(partial).map_err(Failure::Field)
}

/// State shared by every wrapper during one decode.
struct Track {
    transforms: Transforms,
    /// The first failure a visitor raised, carried out beside `serde_json`'s error.
    stash: RefCell<Option<DeError>>,
    /// Where `serde_json` first failed on its own, and what was expected there.
    failed_at: RefCell<Option<(String, Option<Expect>)>>,
}

impl Track {
    /// Keeps a visitor's failure and returns an error to pass through `serde_json`.
    fn stash<E: de::Error>(&self, fault: DeError) -> E {
        let error = E::custom(&fault);
        self.stash.borrow_mut().get_or_insert(fault);
        error
    }

    /// Classifies the data error `serde_json` returned for a value at `chain`,
    /// and forgets what was noted on the way, ready for the next value.
    fn classify(&self, chain: &Chain<'_>, error: &serde_json::Error) -> DeError {
        let failed_at = self.failed_at.take();
        if let Some(fault) = self.stash.take() {
            return fault;
        }
        let _ = error;
        let (path, expect) = failed_at.unwrap_or_else(|| (chain.render(None), None));
        DeError::at_path(path, Problem::Mismatch(expect))
    }

    /// Forgets failures noted while an earlier value decoded.
    fn reset(&self) {
        self.stash.take();
        self.failed_at.take();
    }

    /// Notes where an inner error surfaced first, and returns it unchanged.
    fn failed<E>(&self, chain: &Chain<'_>, expect: Expect, error: E) -> E {
        self.failed_at
            .borrow_mut()
            .get_or_insert_with(|| (chain.render(None), Some(expect)));
        error
    }
}

/// A failure inside a wrapped accessor: a classified one, or a `serde_json`
/// error waiting in the caller's cell.
#[derive(Clone, Debug)]
enum Fault {
    Held,
    De(DeError),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held => f.write_str("the JSON body doesn't parse"),
            Self::De(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Fault {}

impl de::Error for Fault {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::De(<DeError as de::Error>::custom(message))
    }

    fn invalid_type(unexpected: de::Unexpected<'_>, expected: &dyn de::Expected) -> Self {
        Self::De(<DeError as de::Error>::invalid_type(unexpected, expected))
    }

    fn invalid_value(unexpected: de::Unexpected<'_>, expected: &dyn de::Expected) -> Self {
        Self::De(<DeError as de::Error>::invalid_value(unexpected, expected))
    }

    fn invalid_length(length: usize, expected: &dyn de::Expected) -> Self {
        Self::De(<DeError as de::Error>::invalid_length(length, expected))
    }

    fn unknown_variant(variant: &str, expected: &'static [&'static str]) -> Self {
        Self::De(<DeError as de::Error>::unknown_variant(variant, expected))
    }

    fn unknown_field(field: &str, expected: &'static [&'static str]) -> Self {
        Self::De(<DeError as de::Error>::unknown_field(field, expected))
    }

    fn missing_field(field: &'static str) -> Self {
        Self::De(<DeError as de::Error>::missing_field(field))
    }

    fn duplicate_field(field: &'static str) -> Self {
        Self::De(<DeError as de::Error>::duplicate_field(field))
    }
}

/// Returns a visitor's outcome to `serde_json`: a held error as it was, a
/// classified one through the stash.
fn settle<T, E: de::Error>(
    result: Result<T, Fault>,
    held: RefCell<Option<E>>,
    chain: &Chain<'_>,
    track: &Track,
    expect: Expect,
) -> Result<T, E> {
    match result {
        Ok(value) => Ok(value),
        Err(Fault::Held) => Err(held
            .into_inner()
            .unwrap_or_else(|| E::custom("the JSON body doesn't parse"))),
        Err(Fault::De(fault)) => Err(track.stash(fault.locate(chain, Some(expect)))),
    }
}

/// Wraps `serde_json`'s deserializer at one path.
struct Tracked<'c, D> {
    inner: D,
    chain: &'c Chain<'c>,
    track: &'c Track,
}

macro_rules! forward_tracked {
    ($($method:ident($($arg:ident: $ty:ty),*) => $expect:ident;)*) => {$(
        fn $method<V: Visitor<'de>>(self, $($arg: $ty,)* visitor: V) -> Result<V::Value, D::Error> {
            let (chain, track) = (self.chain, self.track);
            self.inner
                .$method($($arg,)* Wrap::plain(visitor, chain, track, Expect::$expect))
                .map_err(|error| track.failed(chain, Expect::$expect, error))
        }
    )*};
}

impl<'de, D: de::Deserializer<'de>> de::Deserializer<'de> for Tracked<'_, D> {
    type Error = D::Error;

    forward_tracked! {
        deserialize_any() => Value;
        deserialize_bool() => Boolean;
        deserialize_i8() => Integer;
        deserialize_i16() => Integer;
        deserialize_i32() => Integer;
        deserialize_i64() => Integer;
        deserialize_i128() => Integer;
        deserialize_u8() => Integer;
        deserialize_u16() => Integer;
        deserialize_u32() => Integer;
        deserialize_u64() => Integer;
        deserialize_u128() => Integer;
        deserialize_f32() => Number;
        deserialize_f64() => Number;
        deserialize_char() => Text;
        deserialize_str() => Text;
        deserialize_string() => Text;
        deserialize_bytes() => Text;
        deserialize_byte_buf() => Text;
        deserialize_unit() => Value;
        deserialize_unit_struct(name: &'static str) => Value;
        deserialize_seq() => List;
        deserialize_tuple(length: usize) => List;
        deserialize_tuple_struct(name: &'static str, length: usize) => List;
        deserialize_map() => Object;
        deserialize_struct(name: &'static str, fields: &'static [&'static str]) => Object;
        deserialize_enum(name: &'static str, variants: &'static [&'static str]) => Choice;
        deserialize_identifier() => Text;
        deserialize_ignored_any() => Value;
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        let (chain, track) = (self.chain, self.track);
        let result = if track.transforms.is_empty() {
            self.inner
                .deserialize_option(Wrap::plain(visitor, chain, track, Expect::Value))
        } else {
            // A transform may turn a string null, which must make the option
            // `None`, so the value is read before the option is decided.
            self.inner.deserialize_any(Wrap {
                optional: true,
                ..Wrap::plain(visitor, chain, track, Expect::Value)
            })
        };
        result.map_err(|error| track.failed(chain, Expect::Value, error))
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, D::Error> {
        let (chain, track) = (self.chain, self.track);
        if name == upload::MARKER {
            // Only a multipart form carries files.
            return Err(track.stash(DeError::at(chain, Problem::Mismatch(Some(Expect::File)))));
        }
        if name == decode::LEAF {
            // The leaf's bytes are read whole first, so a value that fails part
            // way through never leaves the parser inside it. The leaf is then
            // decoded from those bytes, at the same path and with the same
            // transforms, and a failure is caught for the leaf to carry.
            let raw = <&'de RawValue as de::Deserialize<'de>>::deserialize(self.inner)?;
            track.reset();
            let mut inner = serde_json::Deserializer::from_str(raw.get());
            let tracked = Tracked {
                inner: &mut inner,
                chain,
                track,
            };
            let caught = Catch::new(tracked, |error: &serde_json::Error| {
                decode::catch(track.classify(chain, error));
            });
            return visitor
                .visit_newtype_struct(caught)
                .map_err(<D::Error as de::Error>::custom);
        }
        if name == decode::SHAPE {
            // Lists, maps, and structs accept every shape and consume a wrong
            // one whole, so only malformed JSON fails inside them.
            return visitor.visit_newtype_struct(self);
        }
        self.inner
            .deserialize_newtype_struct(name, Wrap::plain(visitor, chain, track, Expect::Value))
            .map_err(|error| track.failed(chain, Expect::Value, error))
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

/// Wraps a type's visitor at one path.
///
/// An `optional` wrapper serves an `Option`'s visitor through `deserialize_any`,
/// so it decides `None` or `Some` after transforms have seen the value.
struct Wrap<'c, V> {
    visitor: V,
    chain: &'c Chain<'c>,
    track: &'c Track,
    expect: Expect,
    optional: bool,
}

impl<'c, V> Wrap<'c, V> {
    fn plain(visitor: V, chain: &'c Chain<'c>, track: &'c Track, expect: Expect) -> Self {
        Self {
            visitor,
            chain,
            track,
            expect,
            optional: false,
        }
    }

    /// Calls the visitor, then settles its outcome for `serde_json`.
    ///
    /// An optional wrapper hands the value to the option's inner type through
    /// a [`Hint`], which notes the kind that type asked for, so a mismatch
    /// names it.
    fn call<T, E: de::Error>(
        self,
        held: RefCell<Option<E>>,
        call: impl FnOnce(V, bool, &Cell<Option<Expect>>, &Chain<'_>) -> Result<T, Fault>,
    ) -> Result<T, E> {
        let Self {
            visitor,
            chain,
            track,
            expect,
            optional,
        } = self;
        let hint = Cell::new(None);
        let result = call(visitor, optional, &hint, chain);
        settle(result, held, chain, track, hint.get().unwrap_or(expect))
    }
}

macro_rules! visit_scalar {
    ($($method:ident($ty:ty);)*) => {$(
        fn $method<E: de::Error>(self, value: $ty) -> Result<V::Value, E> {
            self.call(RefCell::new(None), |visitor, optional, hint, chain| {
                if optional {
                    visitor.visit_some(Hint::new(IntoDeserializer::<'de, Fault>::into_deserializer(value), hint, chain))
                } else {
                    visitor.$method(value)
                }
            })
        }
    )*};
}

macro_rules! visit_plain {
    ($($method:ident($ty:ty);)*) => {$(
        fn $method<E: de::Error>(self, value: $ty) -> Result<V::Value, E> {
            self.call(RefCell::new(None), |visitor, _, _, _| visitor.$method(value))
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for Wrap<'_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.visitor.expecting(formatter)
    }

    visit_scalar! {
        visit_bool(bool);
        visit_i64(i64);
        visit_i128(i128);
        visit_u64(u64);
        visit_u128(u128);
        visit_f64(f64);
        visit_char(char);
    }

    visit_plain! {
        visit_borrowed_bytes(&'de [u8]);
        visit_bytes(&[u8]);
        visit_byte_buf(Vec<u8>);
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<V::Value, E> {
        self.text(Cow::Borrowed(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<V::Value, E> {
        self.text(Cow::Owned(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<V::Value, E> {
        self.text(Cow::Owned(value))
    }

    fn visit_none<E: de::Error>(self) -> Result<V::Value, E> {
        self.call(RefCell::new(None), |visitor, _, _, _| visitor.visit_none())
    }

    fn visit_unit<E: de::Error>(self) -> Result<V::Value, E> {
        self.call(RefCell::new(None), |visitor, optional, _, _| {
            if optional {
                visitor.visit_none()
            } else {
                visitor.visit_unit()
            }
        })
    }

    fn visit_some<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<V::Value, D::Error> {
        self.visitor.visit_some(Tracked {
            inner: deserializer,
            chain: self.chain,
            track: self.track,
        })
    }

    fn visit_newtype_struct<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<V::Value, D::Error> {
        self.visitor.visit_newtype_struct(Tracked {
            inner: deserializer,
            chain: self.chain,
            track: self.track,
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<V::Value, A::Error> {
        let held = RefCell::new(None);
        let mut items = Items {
            inner: seq,
            index: 0,
            chain: self.chain,
            track: self.track,
            held: &held,
        };
        let hint = Cell::new(None);
        let result = if self.optional {
            // A value that doesn't fit may return without reading the list,
            // so what's left is read and ignored to keep the parser in step.
            self.visitor
                .visit_some(Hint::new(SeqAccessDeserializer::new(&mut items), &hint, self.chain))
                .and_then(|value| {
                    while items.next_element::<de::IgnoredAny>()?.is_some() {}
                    Ok(value)
                })
        } else {
            self.visitor.visit_seq(items)
        };
        settle(result, held, self.chain, self.track, hint.get().unwrap_or(self.expect))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<V::Value, A::Error> {
        let held = RefCell::new(None);
        let mut fields = Fields {
            inner: map,
            key: None,
            chain: self.chain,
            track: self.track,
            held: &held,
        };
        let hint = Cell::new(None);
        let result = if self.optional {
            // As for a list: an object a value didn't read is read and ignored.
            self.visitor
                .visit_some(Hint::new(MapAccessDeserializer::new(&mut fields), &hint, self.chain))
                .and_then(|value| {
                    while fields.next_entry::<de::IgnoredAny, de::IgnoredAny>()?.is_some() {}
                    Ok(value)
                })
        } else {
            self.visitor.visit_map(fields)
        };
        settle(result, held, self.chain, self.track, hint.get().unwrap_or(self.expect))
    }

    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<V::Value, A::Error> {
        let held = RefCell::new(None);
        let result = self.visitor.visit_enum(Enum {
            inner: data,
            chain: self.chain,
            track: self.track,
            held: &held,
        });
        settle(result, held, self.chain, self.track, self.expect)
    }
}

impl<'de, V: Visitor<'de>> Wrap<'_, V> {
    /// Runs the transforms over a string, then hands the visitor what's left.
    fn text<E: de::Error>(self, text: Cow<'de, str>) -> Result<V::Value, E> {
        let text = self.track.transforms.apply(self.chain, text);
        self.call(RefCell::new(None), |visitor, optional, hint, chain| {
            match (text, optional) {
                (None, _) => visitor.visit_none(),
                (Some(text), true) => visitor.visit_some(Hint::new(
                    IntoDeserializer::<'de, Fault>::into_deserializer(text),
                    hint,
                    chain,
                )),
                (Some(Cow::Borrowed(text)), false) => visitor.visit_borrowed_str(text),
                (Some(Cow::Owned(text)), false) => visitor.visit_string(text),
            }
        })
    }
}

/// Wraps the deserializer an option's inner type reads, noting the kind it asks for.
struct Hint<'h, D> {
    inner: D,
    hint: &'h Cell<Option<Expect>>,
    chain: &'h Chain<'h>,
}

impl<'h, D> Hint<'h, D> {
    fn new(inner: D, hint: &'h Cell<Option<Expect>>, chain: &'h Chain<'h>) -> Self {
        Self { inner, hint, chain }
    }
}

macro_rules! forward_hint {
    ($($method:ident($($arg:ident: $ty:ty),*) => $expect:ident;)*) => {$(
        fn $method<V: Visitor<'de>>(self, $($arg: $ty,)* visitor: V) -> Result<V::Value, D::Error> {
            self.hint.set(Some(Expect::$expect));
            self.inner.$method($($arg,)* visitor)
        }
    )*};
}

impl<'de, D: de::Deserializer<'de, Error = Fault>> de::Deserializer<'de> for Hint<'_, D> {
    type Error = D::Error;

    fn deserialize_newtype_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, Fault> {
        self.hint.set(Some(Expect::Value));
        if name == decode::LEAF || name == decode::SHAPE {
            let (chain, hint) = (self.chain, self.hint);
            return visitor.visit_newtype_struct(Catch::new(self, move |error: &Fault| {
                if let Fault::De(error) = error {
                    decode::catch(error.clone().locate(chain, hint.get()));
                }
            }));
        }
        self.inner.deserialize_newtype_struct(name, visitor)
    }

    forward_hint! {
        deserialize_any() => Value;
        deserialize_bool() => Boolean;
        deserialize_i8() => Integer;
        deserialize_i16() => Integer;
        deserialize_i32() => Integer;
        deserialize_i64() => Integer;
        deserialize_i128() => Integer;
        deserialize_u8() => Integer;
        deserialize_u16() => Integer;
        deserialize_u32() => Integer;
        deserialize_u64() => Integer;
        deserialize_u128() => Integer;
        deserialize_f32() => Number;
        deserialize_f64() => Number;
        deserialize_char() => Text;
        deserialize_str() => Text;
        deserialize_string() => Text;
        deserialize_bytes() => Text;
        deserialize_byte_buf() => Text;
        deserialize_option() => Value;
        deserialize_unit() => Value;
        deserialize_unit_struct(name: &'static str) => Value;
        deserialize_seq() => List;
        deserialize_tuple(length: usize) => List;
        deserialize_tuple_struct(name: &'static str, length: usize) => List;
        deserialize_map() => Object;
        deserialize_struct(name: &'static str, fields: &'static [&'static str]) => Object;
        deserialize_enum(name: &'static str, variants: &'static [&'static str]) => Choice;
        deserialize_identifier() => Text;
        deserialize_ignored_any() => Value;
    }
}

/// Wraps a seed so the value it reads is tracked at `chain`.
struct Seed<'c, S> {
    seed: S,
    chain: &'c Chain<'c>,
    track: &'c Track,
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for Seed<'_, S> {
    type Value = S::Value;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<S::Value, D::Error> {
        self.seed.deserialize(Tracked {
            inner: deserializer,
            chain: self.chain,
            track: self.track,
        })
    }
}

/// Wraps an object's fields, naming each value's path by its key.
struct Fields<'de, 'c, 'h, A: MapAccess<'de>> {
    inner: A,
    key: Option<String>,
    chain: &'c Chain<'c>,
    track: &'c Track,
    held: &'h RefCell<Option<A::Error>>,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for Fields<'de, '_, '_, A> {
    type Error = Fault;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>, Fault> {
        let mut key = None;
        let seed = KeySeed {
            seed,
            key: &mut key,
            chain: self.chain,
            track: self.track,
        };
        let result = self.inner.next_key_seed(seed);
        self.key = key;
        hold(self.held, result)
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, Fault> {
        let key = self.key.take().unwrap_or_default();
        let chain = self.chain.field(&key);
        let result = self.inner.next_value_seed(Seed {
            seed,
            chain: &chain,
            track: self.track,
        });
        hold(self.held, result)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

/// Wraps a list's items, naming each value's path by its index.
struct Items<'de, 'c, 'h, A: SeqAccess<'de>> {
    inner: A,
    index: usize,
    chain: &'c Chain<'c>,
    track: &'c Track,
    held: &'h RefCell<Option<A::Error>>,
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for Items<'de, '_, '_, A> {
    type Error = Fault;

    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>, Fault> {
        let chain = self.chain.index(self.index);
        self.index += 1;
        let result = self.inner.next_element_seed(Seed {
            seed,
            chain: &chain,
            track: self.track,
        });
        hold(self.held, result)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

/// Wraps an enum's variant and its value, both at the enum's path.
struct Enum<'de, 'c, 'h, A: EnumAccess<'de>> {
    inner: A,
    chain: &'c Chain<'c>,
    track: &'c Track,
    held: &'h RefCell<Option<A::Error>>,
}

impl<'de, 'c, 'h, A: EnumAccess<'de>> EnumAccess<'de> for Enum<'de, 'c, 'h, A> {
    type Error = Fault;
    type Variant = Variant<'de, 'c, 'h, A::Variant>;

    fn variant_seed<S: DeserializeSeed<'de>>(self, seed: S) -> Result<(S::Value, Self::Variant), Fault> {
        let (chain, track, held) = (self.chain, self.track, self.held);
        let (value, variant) = hold(held, self.inner.variant_seed(Seed { seed, chain, track }))?;
        let variant = Variant {
            inner: variant,
            chain,
            track,
            held,
        };
        Ok((value, variant))
    }
}

/// Wraps an enum variant's value.
struct Variant<'de, 'c, 'h, A: VariantAccess<'de>> {
    inner: A,
    chain: &'c Chain<'c>,
    track: &'c Track,
    held: &'h RefCell<Option<A::Error>>,
}

/// Keeps `serde_json`'s error in `held` for the visitor frame above to return.
fn hold<T, E>(held: &RefCell<Option<E>>, result: Result<T, E>) -> Result<T, Fault> {
    result.map_err(|error| {
        *held.borrow_mut() = Some(error);
        Fault::Held
    })
}

impl<'de, A: VariantAccess<'de>> VariantAccess<'de> for Variant<'de, '_, '_, A> {
    type Error = Fault;

    fn unit_variant(self) -> Result<(), Fault> {
        hold(self.held, self.inner.unit_variant())
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Fault> {
        let (chain, track) = (self.chain, self.track);
        hold(self.held, self.inner.newtype_variant_seed(Seed { seed, chain, track }))
    }

    fn tuple_variant<V: Visitor<'de>>(self, length: usize, visitor: V) -> Result<V::Value, Fault> {
        let wrap = Wrap::plain(visitor, self.chain, self.track, Expect::List);
        hold(self.held, self.inner.tuple_variant(length, wrap))
    }

    fn struct_variant<V: Visitor<'de>>(self, fields: &'static [&'static str], visitor: V) -> Result<V::Value, Fault> {
        let wrap = Wrap::plain(visitor, self.chain, self.track, Expect::Object);
        hold(self.held, self.inner.struct_variant(fields, wrap))
    }
}

/// Wraps a key's seed, capturing the key for the value's path.
struct KeySeed<'c, 'k, S> {
    seed: S,
    key: &'k mut Option<String>,
    chain: &'c Chain<'c>,
    track: &'c Track,
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for KeySeed<'_, '_, S> {
    type Value = S::Value;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<S::Value, D::Error> {
        self.seed.deserialize(KeyDe {
            inner: deserializer,
            key: self.key,
            chain: self.chain,
            track: self.track,
        })
    }
}

/// Wraps the deserializer of one object key.
struct KeyDe<'c, 'k, D> {
    inner: D,
    key: &'k mut Option<String>,
    chain: &'c Chain<'c>,
    track: &'c Track,
}

macro_rules! forward_key {
    ($($method:ident($($arg:ident: $ty:ty),*);)*) => {$(
        fn $method<V: Visitor<'de>>(self, $($arg: $ty,)* visitor: V) -> Result<V::Value, D::Error> {
            self.inner.$method($($arg,)* KeyVisitor {
                visitor,
                key: self.key,
                chain: self.chain,
                track: self.track,
            })
        }
    )*};
}

impl<'de, D: de::Deserializer<'de>> de::Deserializer<'de> for KeyDe<'_, '_, D> {
    type Error = D::Error;

    forward_key! {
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
}

/// Wraps a key's visitor, recording the key as it's read.
///
/// Keys aren't transformed. A failure the visitor raises, such as an unknown
/// field, is located at the key under the object's path.
struct KeyVisitor<'c, 'k, V> {
    visitor: V,
    key: &'k mut Option<String>,
    chain: &'c Chain<'c>,
    track: &'c Track,
}

impl<V> KeyVisitor<'_, '_, V> {
    /// Records the key, calls the visitor, and carries out a failure it raises.
    fn call<T, E: de::Error>(self, key: String, call: impl FnOnce(V) -> Result<T, Fault>) -> Result<T, E> {
        let Self {
            visitor,
            key: slot,
            chain,
            track,
        } = self;
        *slot = Some(key);
        call(visitor).map_err(|fault| match fault {
            Fault::De(fault) => track.stash(fault.locate(chain, None)),
            Fault::Held => E::custom("the JSON body doesn't parse"),
        })
    }
}

macro_rules! visit_key {
    ($($method:ident($ty:ty);)*) => {$(
        fn $method<E: de::Error>(self, value: $ty) -> Result<V::Value, E> {
            self.call(value.to_string(), |visitor| visitor.$method(value))
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for KeyVisitor<'_, '_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.visitor.expecting(formatter)
    }

    visit_key! {
        visit_bool(bool);
        visit_i64(i64);
        visit_i128(i128);
        visit_u64(u64);
        visit_u128(u128);
        visit_f64(f64);
        visit_char(char);
        visit_str(&str);
        visit_borrowed_str(&'de str);
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<V::Value, E> {
        self.call(value.clone(), |visitor| visitor.visit_string(value))
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<V::Value, E> {
        self.call(String::from_utf8_lossy(value).into_owned(), |visitor| {
            visitor.visit_bytes(value)
        })
    }

    fn visit_borrowed_bytes<E: de::Error>(self, value: &'de [u8]) -> Result<V::Value, E> {
        self.call(String::from_utf8_lossy(value).into_owned(), |visitor| {
            visitor.visit_borrowed_bytes(value)
        })
    }
}
