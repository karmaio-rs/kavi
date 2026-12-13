use std::sync::Arc;

use crate::{
    dispatch::Next,
    http::{Request, RequestExt, Response},
};

/// Fields [`trim_strings`] leaves as they are by default, and old input never flashes.
pub(crate) const PASSWORDS: [&str; 3] = ["password", "password_confirmation", "current_password"];

/// The fields [`trim_strings`] leaves untrimmed.
///
/// The default exempts `password`, `password_confirmation`, and
/// `current_password`, because a password's whitespace is part of it.
#[derive(Clone, Debug)]
#[must_use]
pub struct TrimOptions {
    except: Arc<[String]>,
}

impl Default for TrimOptions {
    fn default() -> Self {
        Self {
            except: PASSWORDS.iter().copied().map(String::from).collect(),
        }
    }
}

impl TrimOptions {
    /// Trims every field but the password fields.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Also leaves these fields untrimmed, named by their dotted path, such as
    /// `signature` or `address.line_2`.
    pub fn except<I, S>(self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            except: self
                .except
                .iter()
                .cloned()
                .chain(fields.into_iter().map(Into::into))
                .collect(),
        }
    }
}

/// The fields [`empty_strings_to_null`] leaves as empty strings.
///
/// The default exempts none.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct EmptyStringOptions {
    except: Arc<[String]>,
}

impl EmptyStringOptions {
    /// Turns every empty field into null.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Leaves these fields as empty strings, named by their dotted path.
    pub fn except<I, S>(self, fields: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            except: self
                .except
                .iter()
                .cloned()
                .chain(fields.into_iter().map(Into::into))
                .collect(),
        }
    }
}

/// Trims whitespace and NUL bytes from both ends of every text input value.
///
/// It applies whenever the request's input is read, from the query string or
/// the body, by registering a transform with
/// [`transform_input`](RequestExt::transform_input); it never reads the body
/// itself, and [`content`](RequestExt::content) stays exact. Fields named in
/// [`TrimOptions::except`], and the password fields, keep their whitespace.
/// [`defaults`](super::defaults) includes it, before [`empty_strings_to_null`].
#[crate::dispatch::middleware(crate = "crate")]
pub async fn trim_strings(request: &mut Request, next: Next<'_>, options: &TrimOptions) -> Response {
    let except = Arc::clone(&options.except);
    request.transform_input(move |field, value| {
        if exempt(&except, field) {
            return Some(value);
        }
        let trimmed = value.trim_matches(|c: char| c.is_whitespace() || c == '\0');
        Some(if trimmed.len() == value.len() {
            value
        } else {
            trimmed.to_owned()
        })
    });
    next.run(request).await
}

/// Turns every empty text input value into null.
///
/// A null field counts as missing, so an empty optional field reads as
/// `None` and an empty required field fails as required, instead of reading
/// as an empty string. It applies whenever the request's input is read, as
/// [`trim_strings`] does, so register it after `trim_strings` to also turn
/// whitespace-only values into null. Fields named in
/// [`EmptyStringOptions::except`] stay empty strings.
/// [`defaults`](super::defaults) includes it.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn empty_strings_to_null(request: &mut Request, next: Next<'_>, options: &EmptyStringOptions) -> Response {
    let except = Arc::clone(&options.except);
    request.transform_input(move |field, value| (!value.is_empty() || exempt(&except, field)).then_some(value));
    next.run(request).await
}

fn exempt(except: &[String], field: &str) -> bool {
    except.iter().any(|name| name == field)
}
