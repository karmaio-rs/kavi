//! The built-in rules.
//!
//! In `#[validate(..)]`, rules are written by name, as in
//! `#[validate(min_length(3), one_of("draft", "published"))]`: a rule taking
//! a list of values takes them as separate arguments. A rule comparing with
//! another field names it, as in `#[validate(after(starts_on))]`.
//!
//! The functions here build the same rules in code, for a rule of your own
//! that combines them.

use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Display,
    hash::Hash,
    ops::Rem,
};

use regex::Regex;

use super::{Message, Rule};
use crate::http::input::UploadedFile;

fn fail(template: &'static str) -> Result<(), Message> {
    Err(Message::new(template))
}

fn list<V: Display>(values: &[V]) -> String {
    values.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

// --- Text ---

/// Text with at least this many characters.
#[derive(Clone, Copy, Debug)]
pub struct MinLength(pub usize);

/// Text with at least `count` characters.
#[inline]
pub const fn min_length(count: usize) -> MinLength {
    MinLength(count)
}

impl Rule<str> for MinLength {
    fn check(&self, value: &str) -> Result<(), Message> {
        if value.chars().count() >= self.0 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be at least :min characters.").with("min", self.0))
    }
}

/// Text with at most this many characters.
#[derive(Clone, Copy, Debug)]
pub struct MaxLength(pub usize);

/// Text with at most `count` characters.
#[inline]
pub const fn max_length(count: usize) -> MaxLength {
    MaxLength(count)
}

impl Rule<str> for MaxLength {
    fn check(&self, value: &str) -> Result<(), Message> {
        if value.chars().count() <= self.0 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must not be more than :max characters.").with("max", self.0))
    }
}

/// Text with exactly this many characters.
#[derive(Clone, Copy, Debug)]
pub struct Length(pub usize);

/// Text with exactly `count` characters.
#[inline]
pub const fn length(count: usize) -> Length {
    Length(count)
}

impl Rule<str> for Length {
    fn check(&self, value: &str) -> Result<(), Message> {
        if value.chars().count() == self.0 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be :size characters.").with("size", self.0))
    }
}

/// Text made of exactly this many digits.
#[derive(Clone, Copy, Debug)]
pub struct Digits(pub usize);

/// Text made of exactly `count` digits, such as a code.
#[inline]
pub const fn digits(count: usize) -> Digits {
    Digits(count)
}

impl Rule<str> for Digits {
    fn check(&self, value: &str) -> Result<(), Message> {
        if value.len() == self.0 && value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be :digits digits.").with("digits", self.0))
    }
}

macro_rules! char_rule {
    ($(#[$doc:meta] $name:ident, $function:ident, $template:literal, |$ch:ident| $test:expr;)*) => {$(
        #[$doc]
        #[derive(Clone, Copy, Debug)]
        pub struct $name;

        #[$doc]
        #[inline]
        pub const fn $function() -> $name {
            $name
        }

        impl Rule<str> for $name {
            fn check(&self, value: &str) -> Result<(), Message> {
                if value.chars().all(|$ch| $test) {
                    Ok(())
                } else {
                    fail($template)
                }
            }
        }
    )*};
}

char_rule! {
    /// Text made only of letters.
    Alpha, alpha, "The :attribute field must only contain letters.", |ch| ch.is_alphabetic();
    /// Text made only of letters and numbers.
    AlphaNum, alpha_num, "The :attribute field must only contain letters and numbers.", |ch| ch.is_alphanumeric();
    /// Text made only of letters, numbers, dashes, and underscores.
    AlphaDash, alpha_dash, "The :attribute field must only contain letters, numbers, dashes, and underscores.",
        |ch| ch.is_alphanumeric() || ch == '-' || ch == '_';
    /// Text made only of ASCII characters.
    Ascii, ascii, "The :attribute field must only contain single-byte alphanumeric characters and symbols.",
        |ch| ch.is_ascii();
    /// Text with no uppercase letters.
    Lowercase, lowercase, "The :attribute field must be lowercase.", |ch| !ch.is_uppercase();
    /// Text with no lowercase letters.
    Uppercase, uppercase, "The :attribute field must be uppercase.", |ch| !ch.is_lowercase();
}

/// Text starting with one of these prefixes.
#[derive(Clone, Copy, Debug)]
pub struct StartsWith<V, const N: usize>(pub [V; N]);

/// Text starting with one of `prefixes`.
#[inline]
pub const fn starts_with<V: AsRef<str>, const N: usize>(prefixes: [V; N]) -> StartsWith<V, N> {
    StartsWith(prefixes)
}

impl<V: AsRef<str> + Display, const N: usize> Rule<str> for StartsWith<V, N> {
    fn check(&self, value: &str) -> Result<(), Message> {
        if self.0.iter().any(|prefix| value.starts_with(prefix.as_ref())) {
            return Ok(());
        }
        Err(
            Message::new("The :attribute field must start with one of the following: :values.")
                .with("values", list(&self.0)),
        )
    }
}

/// Text ending with one of these suffixes.
#[derive(Clone, Copy, Debug)]
pub struct EndsWith<V, const N: usize>(pub [V; N]);

/// Text ending with one of `suffixes`.
#[inline]
pub const fn ends_with<V: AsRef<str>, const N: usize>(suffixes: [V; N]) -> EndsWith<V, N> {
    EndsWith(suffixes)
}

impl<V: AsRef<str> + Display, const N: usize> Rule<str> for EndsWith<V, N> {
    fn check(&self, value: &str) -> Result<(), Message> {
        if self.0.iter().any(|suffix| value.ends_with(suffix.as_ref())) {
            return Ok(());
        }
        Err(
            Message::new("The :attribute field must end with one of the following: :values.")
                .with("values", list(&self.0)),
        )
    }
}

/// Text matching a pattern.
#[derive(Clone, Copy, Debug)]
pub struct Matches<'r>(pub &'r Regex);

/// Text matching `pattern`.
///
/// In `#[validate(regex("^[a-z]+$"))]` the pattern is checked when the
/// application compiles, and built once.
#[inline]
pub const fn regex(pattern: &Regex) -> Matches<'_> {
    Matches(pattern)
}

impl Rule<str> for Matches<'_> {
    fn check(&self, value: &str) -> Result<(), Message> {
        if self.0.is_match(value) {
            Ok(())
        } else {
            fail("The :attribute field format is invalid.")
        }
    }
}

/// Text not matching a pattern.
#[derive(Clone, Copy, Debug)]
pub struct NotMatches<'r>(pub &'r Regex);

/// Text not matching `pattern`.
#[inline]
pub const fn not_regex(pattern: &Regex) -> NotMatches<'_> {
    NotMatches(pattern)
}

impl Rule<str> for NotMatches<'_> {
    fn check(&self, value: &str) -> Result<(), Message> {
        if self.0.is_match(value) {
            fail("The :attribute field format is invalid.")
        } else {
            Ok(())
        }
    }
}

/// An email address.
#[derive(Clone, Copy, Debug)]
pub struct Email;

/// An email address: a name, `@`, and a domain, with no spaces.
///
/// This checks the address's form only. Whether it receives mail is known
/// only by sending to it.
#[inline]
pub const fn email() -> Email {
    Email
}

impl Rule<str> for Email {
    fn check(&self, value: &str) -> Result<(), Message> {
        let valid = value.rsplit_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && local.len() <= 64
                && !local
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '@')
                && !domain.is_empty()
                && domain.len() <= 255
                && domain.split('.').all(|label| {
                    !label.is_empty()
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label.chars().all(|ch| ch.is_alphanumeric() || ch == '-')
                })
        });
        if valid {
            Ok(())
        } else {
            fail("The :attribute field must be a valid email address.")
        }
    }
}

/// An absolute URL.
#[derive(Clone, Copy, Debug)]
pub struct Url<const N: usize>(pub [&'static str; N]);

/// An absolute URL with an `http` or `https` scheme.
#[inline]
pub const fn url() -> Url<2> {
    Url(["http", "https"])
}

/// An absolute URL with one of `schemes`, written `url("https", "ftp")` in `#[validate(..)]`.
#[inline]
pub const fn url_schemes<const N: usize>(schemes: [&'static str; N]) -> Url<N> {
    Url(schemes)
}

impl<const N: usize> Rule<str> for Url<N> {
    fn check(&self, value: &str) -> Result<(), Message> {
        let valid = !value.chars().any(char::is_whitespace)
            && value.parse::<http::Uri>().is_ok_and(|uri| {
                uri.authority().is_some_and(|authority| !authority.host().is_empty())
                    && uri
                        .scheme_str()
                        .is_some_and(|scheme| self.0.iter().any(|allowed| scheme.eq_ignore_ascii_case(allowed)))
            });
        if valid {
            Ok(())
        } else {
            fail("The :attribute field must be a valid URL.")
        }
    }
}

/// Text formatted as a date or time in this `strftime` format.
#[derive(Clone, Copy, Debug)]
pub struct DateFormat(pub &'static str);

/// Text formatted as a date or time in `format`, such as `"%Y-%m-%d"`.
///
/// Prefer a field of a jiff type, such as `jiff::civil::Date`, which is
/// checked as it decodes. This rule is for text that keeps its form.
#[inline]
pub const fn date_format(format: &'static str) -> DateFormat {
    DateFormat(format)
}

impl Rule<str> for DateFormat {
    fn check(&self, value: &str) -> Result<(), Message> {
        if jiff::fmt::strtime::parse(self.0, value).is_ok() {
            return Ok(());
        }
        Err(Message::new("The :attribute field must match the format :format.").with("format", self.0))
    }
}

/// A time zone name, such as `Europe/Paris`.
#[derive(Clone, Copy, Debug)]
pub struct Timezone;

/// A time zone name from the time zone database, such as `Europe/Paris`.
#[inline]
pub const fn timezone() -> Timezone {
    Timezone
}

impl Rule<str> for Timezone {
    fn check(&self, value: &str) -> Result<(), Message> {
        if jiff::tz::TimeZone::get(value).is_ok() {
            Ok(())
        } else {
            fail("The :attribute field must be a valid timezone.")
        }
    }
}

// --- Formats ---

macro_rules! format_rules {
    ($($(#[$doc:meta])* $name:ident, $function:ident, $template:literal, |$value:ident| $test:expr;)*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug)]
        pub struct $name;

        $(#[$doc])*
        #[inline]
        pub const fn $function() -> $name {
            $name
        }

        impl Rule<str> for $name {
            fn check(&self, $value: &str) -> Result<(), Message> {
                if $test { Ok(()) } else { fail($template) }
            }
        }
    )*};
}

format_rules! {
    /// A UUID in its hyphenated form, such as `67e55044-10b1-426f-9247-bb680e5fe0c8`, in either case.
    ///
    /// To work with the value as a UUID, declare the field as `uuid::Uuid`
    /// with the `uuid` feature instead.
    Uuid, uuid, "The :attribute field must be a valid UUID.", |value| is_uuid(value);
    /// A ULID: 26 Crockford base32 characters, such as `01ARZ3NDEKTSV4RRFFQ69G5FAV`, in either case.
    Ulid, ulid, "The :attribute field must be a valid ULID.", |value| is_ulid(value);
    /// Text holding a JSON document.
    Json, json, "The :attribute field must be a valid JSON string.",
        |value| serde_json::from_str::<serde::de::IgnoredAny>(value).is_ok();
    /// A MAC address: six pairs of hex digits separated by `:` or `-`, such as `00:1a:2b:3c:4d:5e`.
    MacAddress, mac_address, "The :attribute field must be a valid MAC address.", |value| is_mac_address(value);
    /// A hex color: `#` and three, four, six, or eight hex digits, such as `#ff8800`.
    HexColor, hex_color, "The :attribute field must be a valid hexadecimal color.",
        |value| value.strip_prefix('#').is_some_and(|digits| {
            matches!(digits.len(), 3 | 4 | 6 | 8) && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
    /// An IPv4 or IPv6 address, kept as text.
    ///
    /// To work with the value as an address, declare the field as
    /// `std::net::IpAddr` instead, which is checked as it decodes.
    Ip, ip, "The :attribute field must be a valid IP address.", |value| value.parse::<std::net::IpAddr>().is_ok();
    /// An IPv4 address, kept as text.
    Ipv4, ipv4, "The :attribute field must be a valid IPv4 address.", |value| value.parse::<std::net::Ipv4Addr>().is_ok();
    /// An IPv6 address, kept as text.
    Ipv6, ipv6, "The :attribute field must be a valid IPv6 address.", |value| value.parse::<std::net::Ipv6Addr>().is_ok();
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn is_ulid(value: &str) -> bool {
    // Crockford base32 leaves out I, L, O, and U. The first character is at
    // most 7, since a ULID holds 128 bits.
    let crockford = |byte: u8| byte.is_ascii_digit() || (byte.is_ascii_alphabetic() && !b"ILOUilou".contains(&byte));
    let bytes = value.as_bytes();
    bytes.len() == 26 && (b'0'..=b'7').contains(&bytes[0]) && bytes.iter().all(|byte| crockford(*byte))
}

fn is_mac_address(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(&separator) = bytes.get(2) else {
        return false;
    };
    (separator == b':' || separator == b'-')
        && bytes.len() == 17
        && bytes.iter().enumerate().all(|(index, byte)| {
            if index % 3 == 2 {
                *byte == separator
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

// --- Choices ---

/// A value equal to one of these.
#[derive(Clone, Copy, Debug)]
pub struct OneOf<V, const N: usize>(pub [V; N]);

/// A value equal to one of `values`.
#[inline]
pub const fn one_of<V, const N: usize>(values: [V; N]) -> OneOf<V, N> {
    OneOf(values)
}

impl<T: ?Sized + PartialEq, V: Borrow<T>, const N: usize> Rule<T> for OneOf<V, N> {
    fn check(&self, value: &T) -> Result<(), Message> {
        if self.0.iter().any(|allowed| allowed.borrow() == value) {
            Ok(())
        } else {
            fail("The selected :attribute is invalid.")
        }
    }
}

/// A value equal to none of these.
#[derive(Clone, Copy, Debug)]
pub struct NotOneOf<V, const N: usize>(pub [V; N]);

/// A value equal to none of `values`.
#[inline]
pub const fn not_one_of<V, const N: usize>(values: [V; N]) -> NotOneOf<V, N> {
    NotOneOf(values)
}

impl<T: ?Sized + PartialEq, V: Borrow<T>, const N: usize> Rule<T> for NotOneOf<V, N> {
    fn check(&self, value: &T) -> Result<(), Message> {
        if self.0.iter().any(|denied| denied.borrow() == value) {
            fail("The selected :attribute is invalid.")
        } else {
            Ok(())
        }
    }
}

// --- Numbers ---

/// A number at least this large.
#[derive(Clone, Copy, Debug)]
pub struct Min<N>(pub N);

/// A number at least `bound`.
#[inline]
pub const fn min<N>(bound: N) -> Min<N> {
    Min(bound)
}

impl<N: PartialOrd + Display> Rule<N> for Min<N> {
    fn check(&self, value: &N) -> Result<(), Message> {
        if *value >= self.0 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be at least :min.").with("min", &self.0))
    }
}

/// A number at most this large.
#[derive(Clone, Copy, Debug)]
pub struct Max<N>(pub N);

/// A number at most `bound`.
#[inline]
pub const fn max<N>(bound: N) -> Max<N> {
    Max(bound)
}

impl<N: PartialOrd + Display> Rule<N> for Max<N> {
    fn check(&self, value: &N) -> Result<(), Message> {
        if *value <= self.0 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must not be greater than :max.").with("max", &self.0))
    }
}

/// A number between two bounds, inclusive.
#[derive(Clone, Copy, Debug)]
pub struct Between<N>(pub N, pub N);

/// A number from `low` to `high`, inclusive.
#[inline]
pub const fn between<N>(low: N, high: N) -> Between<N> {
    Between(low, high)
}

impl<N: PartialOrd + Display> Rule<N> for Between<N> {
    fn check(&self, value: &N) -> Result<(), Message> {
        if *value >= self.0 && *value <= self.1 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be between :min and :max.")
            .with("min", &self.0)
            .with("max", &self.1))
    }
}

/// A number that's a multiple of this one.
#[derive(Clone, Copy, Debug)]
pub struct MultipleOf<N>(pub N);

/// A number that's a multiple of `step`.
#[inline]
pub const fn multiple_of<N>(step: N) -> MultipleOf<N> {
    MultipleOf(step)
}

impl<N: Copy + Rem<Output = N> + PartialEq + Default + Display> Rule<N> for MultipleOf<N> {
    fn check(&self, value: &N) -> Result<(), Message> {
        if self.0 != N::default() && *value % self.0 == N::default() {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be a multiple of :value.").with("value", self.0))
    }
}

// --- Lists ---

/// A collection whose items can be counted.
pub trait Collection {
    /// Returns how many items it holds.
    fn count(&self) -> usize;
}

impl<T> Collection for [T] {
    #[inline]
    fn count(&self) -> usize {
        self.len()
    }
}

impl<T, S> Collection for HashMap<String, T, S> {
    #[inline]
    fn count(&self) -> usize {
        self.len()
    }
}

impl<T> Collection for BTreeMap<String, T> {
    #[inline]
    fn count(&self) -> usize {
        self.len()
    }
}

impl<T, S> Collection for HashSet<T, S> {
    #[inline]
    fn count(&self) -> usize {
        self.len()
    }
}

impl<T> Collection for BTreeSet<T> {
    #[inline]
    fn count(&self) -> usize {
        self.len()
    }
}

/// A list with at least this many items.
#[derive(Clone, Copy, Debug)]
pub struct MinItems(pub usize);

/// A list with at least `count` items.
#[inline]
pub const fn min_items(count: usize) -> MinItems {
    MinItems(count)
}

impl<C: Collection + ?Sized> Rule<C> for MinItems {
    fn check(&self, value: &C) -> Result<(), Message> {
        if value.count() >= self.0 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must have at least :min items.").with("min", self.0))
    }
}

/// A list with at most this many items.
#[derive(Clone, Copy, Debug)]
pub struct MaxItems(pub usize);

/// A list with at most `count` items.
#[inline]
pub const fn max_items(count: usize) -> MaxItems {
    MaxItems(count)
}

impl<C: Collection + ?Sized> Rule<C> for MaxItems {
    fn check(&self, value: &C) -> Result<(), Message> {
        if value.count() <= self.0 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must not have more than :max items.").with("max", self.0))
    }
}

/// A list with no repeated items.
#[derive(Clone, Copy, Debug)]
pub struct Distinct;

/// A list with no repeated items.
///
/// Items are compared by hashing, so it checks lists of text, integers,
/// and enums, not floating-point numbers.
#[inline]
pub const fn distinct() -> Distinct {
    Distinct
}

impl<T: Eq + Hash> Rule<[T]> for Distinct {
    fn check(&self, value: &[T]) -> Result<(), Message> {
        let mut seen = HashSet::with_capacity(value.len());
        let repeated = !value.iter().all(|item| seen.insert(item));
        if repeated {
            fail("The :attribute field has a duplicate value.")
        } else {
            Ok(())
        }
    }
}

/// A list holding every one of these values.
#[derive(Clone, Copy, Debug)]
pub struct Contains<V, const N: usize>(pub [V; N]);

/// A list holding every one of `values`.
#[inline]
pub const fn contains<V, const N: usize>(values: [V; N]) -> Contains<V, N> {
    Contains(values)
}

impl<T: PartialEq<V>, V: Display, const N: usize> Rule<[T]> for Contains<V, N> {
    fn check(&self, value: &[T]) -> Result<(), Message> {
        if self.0.iter().all(|wanted| value.iter().any(|item| item == wanted)) {
            return Ok(());
        }
        Err(Message::new("The :attribute field is missing a required value.").with("values", list(&self.0)))
    }
}

/// A list holding none of these values.
#[derive(Clone, Copy, Debug)]
pub struct DoesntContain<V, const N: usize>(pub [V; N]);

/// A list holding none of `values`.
#[inline]
pub const fn doesnt_contain<V, const N: usize>(values: [V; N]) -> DoesntContain<V, N> {
    DoesntContain(values)
}

impl<T: PartialEq<V>, V: Display, const N: usize> Rule<[T]> for DoesntContain<V, N> {
    fn check(&self, value: &[T]) -> Result<(), Message> {
        if self.0.iter().any(|denied| value.iter().any(|item| item == denied)) {
            return Err(
                Message::new("The :attribute field must not contain any of the following: :values.")
                    .with("values", list(&self.0)),
            );
        }
        Ok(())
    }
}

// --- Comparisons with another field ---

#[derive(Clone, Copy, Debug)]
enum Compare {
    Same,
    Confirmed,
    Different,
    Gt,
    Gte,
    Lt,
    Lte,
    After,
    AfterOrEqual,
    Before,
    BeforeOrEqual,
}

/// A comparison with the value of another field.
#[derive(Clone, Copy, Debug)]
pub struct Other<'v, T: ?Sized> {
    other: &'v T,
    label: &'static str,
    compare: Compare,
}

macro_rules! compare_rules {
    ($($(#[$doc:meta])* $function:ident => $compare:ident;)*) => {$(
        $(#[$doc])*
        #[inline]
        pub const fn $function<'v, T: ?Sized>(other: &'v T, label: &'static str) -> Other<'v, T> {
            Other { other, label, compare: Compare::$compare }
        }
    )*};
}

compare_rules! {
    /// A value equal to another field's.
    same => Same;
    /// A value equal to its `_confirmation` field's.
    confirmed => Confirmed;
    /// A value different from another field's.
    different => Different;
    /// A value greater than another field's.
    gt => Gt;
    /// A value greater than or equal to another field's.
    gte => Gte;
    /// A value less than another field's.
    lt => Lt;
    /// A value less than or equal to another field's.
    lte => Lte;
    /// A date or time after another field's.
    after => After;
    /// A date or time after or at another field's.
    after_or_equal => AfterOrEqual;
    /// A date or time before another field's.
    before => Before;
    /// A date or time before or at another field's.
    before_or_equal => BeforeOrEqual;
}

impl<T: PartialOrd + ?Sized> Rule<T> for Other<'_, T> {
    fn check(&self, value: &T) -> Result<(), Message> {
        use std::cmp::Ordering::{Equal, Greater, Less};

        let ordering = value.partial_cmp(self.other);
        let (passes, template) = match self.compare {
            Compare::Same => (ordering == Some(Equal), "The :attribute field must match :other."),
            Compare::Confirmed => (
                ordering == Some(Equal),
                "The :attribute field confirmation does not match.",
            ),
            Compare::Different => (
                ordering != Some(Equal),
                "The :attribute field and :other must be different.",
            ),
            Compare::Gt => (
                ordering == Some(Greater),
                "The :attribute field must be greater than :other.",
            ),
            Compare::Gte => (
                matches!(ordering, Some(Greater | Equal)),
                "The :attribute field must be greater than or equal to :other.",
            ),
            Compare::Lt => (ordering == Some(Less), "The :attribute field must be less than :other."),
            Compare::Lte => (
                matches!(ordering, Some(Less | Equal)),
                "The :attribute field must be less than or equal to :other.",
            ),
            Compare::After => (
                ordering == Some(Greater),
                "The :attribute field must be a date after :other.",
            ),
            Compare::AfterOrEqual => (
                matches!(ordering, Some(Greater | Equal)),
                "The :attribute field must be a date after or equal to :other.",
            ),
            Compare::Before => (
                ordering == Some(Less),
                "The :attribute field must be a date before :other.",
            ),
            Compare::BeforeOrEqual => (
                matches!(ordering, Some(Less | Equal)),
                "The :attribute field must be a date before or equal to :other.",
            ),
        };
        if passes {
            Ok(())
        } else {
            Err(Message::new(template).with("other", self.label))
        }
    }
}

// --- Dates relative to today ---

/// A date or time whose calendar day can be compared with today's.
///
/// Today is the current day in UTC.
pub trait Day {
    /// Returns the value's calendar day.
    fn day(&self) -> jiff::civil::Date;
}

impl Day for jiff::civil::Date {
    #[inline]
    fn day(&self) -> jiff::civil::Date {
        *self
    }
}

impl Day for jiff::civil::DateTime {
    #[inline]
    fn day(&self) -> jiff::civil::Date {
        self.date()
    }
}

impl Day for jiff::ZonedDateTime {
    #[inline]
    fn day(&self) -> jiff::civil::Date {
        self.with_time_zone(jiff::tz::TimeZone::UTC).date()
    }
}

impl Day for jiff::Timestamp {
    #[inline]
    fn day(&self) -> jiff::civil::Date {
        self.to_zoned_datetime(jiff::tz::TimeZone::UTC).date()
    }
}

fn today() -> jiff::civil::Date {
    jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::UTC).date()
}

macro_rules! day_rules {
    ($($(#[$doc:meta])* $name:ident, $function:ident, $template:literal, |$day:ident, $today:ident| $test:expr;)*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug)]
        pub struct $name;

        $(#[$doc])*
        #[inline]
        pub const fn $function() -> $name {
            $name
        }

        impl<T: Day> Rule<T> for $name {
            fn check(&self, value: &T) -> Result<(), Message> {
                let $day = value.day();
                let $today = today();
                if $test { Ok(()) } else { fail($template) }
            }
        }
    )*};
}

day_rules! {
    /// A date after today, in UTC.
    AfterToday, after_today, "The :attribute field must be a date after today.", |day, today| day > today;
    /// A date of today or later, in UTC.
    TodayOrAfter, today_or_after, "The :attribute field must be a date after or equal to today.", |day, today| day >= today;
    /// A date before today, in UTC.
    BeforeToday, before_today, "The :attribute field must be a date before today.", |day, today| day < today;
    /// A date of today or earlier, in UTC.
    TodayOrBefore, today_or_before, "The :attribute field must be a date before or equal to today.", |day, today| day <= today;
}

// --- Files ---

/// An image: a JPEG, PNG, GIF, BMP, or WebP file.
#[derive(Clone, Copy, Debug)]
pub struct Image;

/// An image: a JPEG, PNG, GIF, BMP, or WebP file, judged by its contents.
///
/// SVG isn't accepted: it's text, which has no signature to recognize, and
/// it can carry scripts. Check SVG uploads with [`extensions`] and handle
/// them as untrusted text.
#[inline]
pub const fn image() -> Image {
    Image
}

impl Rule<UploadedFile> for Image {
    fn check(&self, value: &UploadedFile) -> Result<(), Message> {
        const IMAGES: [&str; 5] = ["jpg", "png", "gif", "bmp", "webp"];
        let image = value.extension().is_some_and(|extension| IMAGES.contains(&extension));
        if image {
            Ok(())
        } else {
            fail("The :attribute field must be an image.")
        }
    }
}

/// A file whose contents are of one of these types, by extension.
#[derive(Clone, Copy, Debug)]
pub struct Mimes<const N: usize>(pub [&'static str; N]);

/// A file whose contents are of one of these types, named by extension, as in `mimes("pdf", "png")`.
///
/// The type is judged by the file's contents, not the name the client gave
/// it, so only formats with a binary signature can match: images, PDFs,
/// archives, audio, video, and office documents. Text formats such as CSV,
/// JSON, and SVG have none; check those with [`extensions`].
#[inline]
pub const fn mimes<const N: usize>(extensions: [&'static str; N]) -> Mimes<N> {
    Mimes(extensions)
}

impl<const N: usize> Rule<UploadedFile> for Mimes<N> {
    fn check(&self, value: &UploadedFile) -> Result<(), Message> {
        let matches = value.extension().is_some_and(|extension| {
            self.0
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(extension) || (*allowed == "jpeg" && extension == "jpg"))
        });
        if matches {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be a file of type: :values.").with("values", list(&self.0)))
    }
}

/// A file whose name ends with one of these extensions.
#[derive(Clone, Copy, Debug)]
pub struct Extensions<const N: usize>(pub [&'static str; N]);

/// A file whose client-given name ends with one of `extensions`.
///
/// Pair it with [`mimes`], which checks the contents: the name is the client's word.
#[inline]
pub const fn extensions<const N: usize>(extensions: [&'static str; N]) -> Extensions<N> {
    Extensions(extensions)
}

impl<const N: usize> Rule<UploadedFile> for Extensions<N> {
    fn check(&self, value: &UploadedFile) -> Result<(), Message> {
        let matches = value
            .client_extension()
            .is_some_and(|extension| self.0.iter().any(|allowed| allowed.eq_ignore_ascii_case(extension)));
        if matches {
            return Ok(());
        }
        Err(
            Message::new("The :attribute field must have one of the following extensions: :values.")
                .with("values", list(&self.0)),
        )
    }
}

/// A file of at least this many kilobytes.
#[derive(Clone, Copy, Debug)]
pub struct MinKilobytes(pub u64);

/// A file of at least `size` kilobytes.
#[inline]
pub const fn min_kilobytes(size: u64) -> MinKilobytes {
    MinKilobytes(size)
}

impl Rule<UploadedFile> for MinKilobytes {
    fn check(&self, value: &UploadedFile) -> Result<(), Message> {
        if value.size() >= self.0 * 1024 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must be at least :min kilobytes.").with("min", self.0))
    }
}

/// A file of at most this many kilobytes.
#[derive(Clone, Copy, Debug)]
pub struct MaxKilobytes(pub u64);

/// A file of at most `size` kilobytes.
#[inline]
pub const fn max_kilobytes(size: u64) -> MaxKilobytes {
    MaxKilobytes(size)
}

impl Rule<UploadedFile> for MaxKilobytes {
    fn check(&self, value: &UploadedFile) -> Result<(), Message> {
        if value.size() <= self.0 * 1024 {
            return Ok(());
        }
        Err(Message::new("The :attribute field must not be greater than :max kilobytes.").with("max", self.0))
    }
}
