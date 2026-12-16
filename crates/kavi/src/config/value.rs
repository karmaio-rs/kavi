use std::{
    borrow::Cow,
    error::Error as StdError,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::{
        NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroI128, NonZeroIsize, NonZeroU8, NonZeroU16, NonZeroU32,
        NonZeroU64, NonZeroU128, NonZeroUsize,
    },
    path::PathBuf,
    str::FromStr,
    time::Duration,
};

use jiff::SignedDuration;

use crate::http::Uri;

/// Parses one environment variable's text into a configuration value.
///
/// Implement it for application types read from the environment, such as a
/// log level or a region. Collections and optional values don't implement it
/// themselves: a `Vec<T>` field splits the variable on its separator and
/// parses each item with `T`'s implementation, and an `Option<T>` field is
/// `None` when the variable is unset.
///
/// ```rust
/// use kavi::config::{FromEnv, ValueError};
///
/// enum Region { Us, Eu }
///
/// impl FromEnv for Region {
///     fn from_env(value: &str) -> Result<Self, ValueError> {
///         match value {
///             "us" => Ok(Self::Us),
///             "eu" => Ok(Self::Eu),
///             _ => Err(ValueError::expected("`us` or `eu`")),
///         }
///     }
/// }
/// ```
pub trait FromEnv: Sized {
    /// Parses the variable's text.
    ///
    /// # Errors
    /// Returns a [`ValueError`] describing what the value should look like.
    /// The rejected text itself is never included in reports, because it may
    /// be a secret.
    fn from_env(value: &str) -> Result<Self, ValueError>;
}

/// Why a variable's text isn't a valid value.
///
/// It describes the expected form or the parser's reason, never the rejected
/// text. Any standard error converts into it, so `?` works on `FromStr`
/// failures.
#[derive(Clone, Debug)]
pub struct ValueError {
    reason: Cow<'static, str>,
}

impl ValueError {
    /// Describes the form the value should have, such as "a port number".
    pub fn expected(form: impl Into<Cow<'static, str>>) -> Self {
        let form = form.into();
        Self {
            reason: Cow::Owned(format!("expected {form}")),
        }
    }

    /// Describes why the value is invalid.
    pub fn new(reason: impl Into<Cow<'static, str>>) -> Self {
        Self { reason: reason.into() }
    }
}

impl fmt::Display for ValueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl<E: StdError> From<E> for ValueError {
    fn from(error: E) -> Self {
        Self::new(error.to_string())
    }
}

impl FromEnv for String {
    #[inline]
    fn from_env(value: &str) -> Result<Self, ValueError> {
        Ok(value.to_owned())
    }
}

/// Accepts `true`, `false`, `1`, `0`, `yes`, `no`, `on`, and `off`, ignoring case.
impl FromEnv for bool {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        const TRUE: [&str; 4] = ["true", "1", "yes", "on"];
        const FALSE: [&str; 4] = ["false", "0", "no", "off"];
        let value = value.trim();
        if TRUE.iter().any(|word| value.eq_ignore_ascii_case(word)) {
            Ok(true)
        } else if FALSE.iter().any(|word| value.eq_ignore_ascii_case(word)) {
            Ok(false)
        } else {
            Err(ValueError::expected(
                "`true`, `false`, `1`, `0`, `yes`, `no`, `on`, or `off`",
            ))
        }
    }
}

/// Accepts one or more `<integer><unit>` parts, such as `10s`, `250ms`, or `1h30m`.
///
/// The units are `ns`, `us`, `ms`, `s`, `m`, `h`, and `d`, where a day is 24
/// hours. A bare `0` is zero. Durations are never negative.
impl FromEnv for SignedDuration {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        parse_duration(value.trim())
            .and_then(|duration| SignedDuration::try_from(duration).ok())
            .ok_or_else(|| ValueError::expected("a duration such as `10s`, `250ms`, or `1h30m`"))
    }
}

fn parse_duration(text: &str) -> Option<Duration> {
    if text == "0" {
        return Some(Duration::ZERO);
    }
    if text.is_empty() {
        return None;
    }
    let mut total = Duration::ZERO;
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if digits == 0 {
            return None;
        }
        let amount: u64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let unit = rest.find(|c: char| c.is_ascii_digit()).unwrap_or(rest.len());
        let part = match &rest[..unit] {
            "ns" => Duration::from_nanos(amount),
            "us" | "µs" => Duration::from_micros(amount),
            "ms" => Duration::from_millis(amount),
            "s" => Duration::from_secs(amount),
            "m" => Duration::from_secs(amount.checked_mul(60)?),
            "h" => Duration::from_secs(amount.checked_mul(60 * 60)?),
            "d" => Duration::from_secs(amount.checked_mul(24 * 60 * 60)?),
            _ => return None,
        };
        rest = &rest[unit..];
        total = total.checked_add(part)?;
    }
    Some(total)
}

/// Implements [`FromEnv`] through `FromStr`, describing the expected form on failure.
macro_rules! from_str {
    ($($ty:ty => $form:literal),+ $(,)?) => {$(
        impl FromEnv for $ty {
            #[inline]
            fn from_env(value: &str) -> Result<Self, ValueError> {
                <$ty as FromStr>::from_str(value.trim()).map_err(|_| ValueError::expected($form))
            }
        }
    )+};
}

from_str! {
    u8 => "an integer from 0 to 255",
    u16 => "an integer from 0 to 65535",
    u32 => "a non-negative integer",
    u64 => "a non-negative integer",
    u128 => "a non-negative integer",
    usize => "a non-negative integer",
    i8 => "an integer from -128 to 127",
    i16 => "an integer from -32768 to 32767",
    i32 => "an integer",
    i64 => "an integer",
    i128 => "an integer",
    isize => "an integer",
    NonZeroU8 => "an integer from 1 to 255",
    NonZeroU16 => "an integer from 1 to 65535",
    NonZeroU32 => "a positive integer",
    NonZeroU64 => "a positive integer",
    NonZeroU128 => "a positive integer",
    NonZeroUsize => "a positive integer",
    NonZeroI8 => "a non-zero integer",
    NonZeroI16 => "a non-zero integer",
    NonZeroI32 => "a non-zero integer",
    NonZeroI64 => "a non-zero integer",
    NonZeroI128 => "a non-zero integer",
    NonZeroIsize => "a non-zero integer",
    f32 => "a number",
    f64 => "a number",
    char => "a single character",
    IpAddr => "an IP address",
    Ipv4Addr => "an IPv4 address",
    Ipv6Addr => "an IPv6 address",
    SocketAddr => "a socket address such as `127.0.0.1:8080`",
    Uri => "a URI",
}

impl FromEnv for PathBuf {
    #[inline]
    fn from_env(value: &str) -> Result<Self, ValueError> {
        Ok(PathBuf::from(value))
    }
}
