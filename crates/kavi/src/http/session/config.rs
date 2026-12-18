//! The `session` config section.

use std::{fmt, path::PathBuf};

use jiff::SignedDuration;

use crate::{
    config::{AppConfig, FieldSpec, FromEnv, Loader, Section, ValueError},
    http::cookie::SameSite,
};

/// Where sessions are kept, how long they last, and the session cookie's attributes.
///
/// Every application with the `session` feature loads it; there is nothing to
/// declare. Inject it as `&SessionConfig`.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | [`driver`](Self::driver) | `SESSION_DRIVER` | `cookie` |
/// | [`lifetime`](Self::lifetime) | `SESSION_LIFETIME` | `120` minutes |
/// | [`expire_on_close`](Self::expire_on_close) | `SESSION_EXPIRE_ON_CLOSE` | `false` |
/// | [`encrypt`](Self::encrypt) | `SESSION_ENCRYPT` | `false` |
/// | [`cookie`](Self::cookie) | `SESSION_COOKIE` | `APP_NAME` as a slug, then `_session` |
/// | [`path`](Self::path) | `SESSION_PATH` | `/` |
/// | [`domain`](Self::domain) | `SESSION_DOMAIN` | none |
/// | [`secure`](Self::secure) | `SESSION_SECURE_COOKIE` | none |
/// | [`http_only`](Self::http_only) | `SESSION_HTTP_ONLY` | `true` |
/// | [`same_site`](Self::same_site) | `SESSION_SAME_SITE` | `lax` |
///
/// [`files`](Self::files) and [`lottery`](Self::lottery) have no variable.
/// To change them, amend the section in `with_config`:
///
/// ```rust
/// use kavi::{Application, http::session::{Lottery, SessionConfig}};
///
/// let configuration = Application::configure().with_config(|sections| {
///     sections.amend::<SessionConfig>(|session, _loader| session.lottery = Lottery::odds(1, 50));
/// });
/// ```
#[derive(Clone, Debug, Section)]
#[section(crate = "crate")]
#[non_exhaustive]
pub struct SessionConfig {
    /// Where sessions are kept. The default is the encrypted session cookie.
    #[env("SESSION_DRIVER", default = "cookie")]
    pub driver: SessionDriver,
    /// How long an idle session lasts. `SESSION_LIFETIME` is in minutes, or a
    /// duration with a unit, such as `2h`.
    #[section(with = load_lifetime)]
    pub lifetime: SignedDuration,
    /// Whether the session ends when the browser closes.
    #[env("SESSION_EXPIRE_ON_CLOSE", default = "false")]
    pub expire_on_close: bool,
    /// Whether stores other than the cookie encrypt the session's data. The
    /// `cookie` driver always encrypts.
    #[env("SESSION_ENCRYPT", default = "false")]
    pub encrypt: bool,
    /// The directory where the `file` driver keeps sessions. A relative path
    /// is under the application's base path.
    #[section(default = PathBuf::from("storage/framework/sessions"))]
    pub files: PathBuf,
    /// The odds that a request also removes expired sessions.
    #[section(default = Lottery::odds(2, 100))]
    pub lottery: Lottery,
    /// The session cookie's name.
    #[section(with = load_cookie)]
    pub cookie: String,
    /// The path the browser sends the session cookie for.
    #[env("SESSION_PATH", default = "/")]
    pub path: String,
    /// The domain the browser sends the session cookie for. `None` sends it
    /// only to the host that set it.
    #[env("SESSION_DOMAIN")]
    pub domain: Option<String>,
    /// Whether the browser sends the cookie only over HTTPS. `None` decides
    /// from `APP_URL`: only over HTTPS when it starts with `https`.
    #[env("SESSION_SECURE_COOKIE")]
    pub secure: Option<bool>,
    /// Whether the cookie is hidden from JavaScript.
    #[env("SESSION_HTTP_ONLY", default = "true")]
    pub http_only: bool,
    /// The cookie's `SameSite` attribute.
    #[section(with = load_same_site)]
    pub same_site: SameSite,
}

impl SessionConfig {
    /// Returns whether the session cookie is sent only over HTTPS.
    pub fn is_secure(&self, app: &AppConfig) -> bool {
        self.secure.unwrap_or_else(|| app.url.scheme_str() == Some("https"))
    }

    /// Returns the directory the `file` driver uses, resolved against the base path.
    pub fn files_path(&self, app: &AppConfig) -> PathBuf {
        app.base_path.join(&self.files)
    }
}

/// Reads `SESSION_LIFETIME`, in minutes or as a duration with a unit.
fn load_lifetime(loader: &mut Loader<'_>) -> Option<SignedDuration> {
    loader
        .field::<Lifetime>(FieldSpec::new("SESSION_LIFETIME").default("120"))
        .map(|lifetime| lifetime.0)
}

/// Reads `SESSION_COOKIE`, or names the cookie after the application.
fn load_cookie(loader: &mut Loader<'_>) -> Option<String> {
    let cookie = loader.field::<Option<String>>(FieldSpec::new("SESSION_COOKIE"))?;
    Some(cookie.unwrap_or_else(|| {
        // The `app` section loads first. When it failed, its problems stop
        // startup, so the name used here is never seen.
        let name = loader.section::<AppConfig>().map_or("kavi", |app| app.name.as_str());
        format!("{}_session", slug(name))
    }))
}

/// Reads `SESSION_SAME_SITE`.
fn load_same_site(loader: &mut Loader<'_>) -> Option<SameSite> {
    loader
        .field::<CookieSameSite>(FieldSpec::new("SESSION_SAME_SITE").default("lax"))
        .map(|same_site| same_site.0)
}

/// Where sessions are kept, read from `SESSION_DRIVER`.
///
/// Names are case-insensitive. Any name other than the built-in ones selects a
/// driver that the application or a package registers, and a name nothing
/// registers stops the application from starting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionDriver {
    /// Keeps the whole session in the encrypted session cookie.
    #[default]
    Cookie,
    /// Keeps each session in a file in [`SessionConfig::files`].
    File,
    /// Keeps sessions in the process's memory, for tests. They're lost when
    /// the process exits.
    Memory,
    /// A driver the application or a package registers, by its lowercase name.
    Custom(String),
}

impl SessionDriver {
    /// Returns the driver's name, as `SESSION_DRIVER` spells it.
    pub fn name(&self) -> &str {
        match self {
            Self::Cookie => "cookie",
            Self::File => "file",
            Self::Memory => "memory",
            Self::Custom(name) => name,
        }
    }
}

impl fmt::Display for SessionDriver {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl FromEnv for SessionDriver {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "" => {
                return Err(ValueError::expected(
                    "a session driver name, such as `cookie` or `file`",
                ));
            }
            "cookie" => Self::Cookie,
            "file" => Self::File,
            "memory" => Self::Memory,
            name => Self::Custom(name.to_owned()),
        })
    }
}

/// The odds that something happens, such as removing expired sessions on a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lottery {
    chances: u32,
    out_of: u32,
}

impl Lottery {
    /// Wins `chances` times in `out_of`, such as `Lottery::odds(2, 100)`.
    ///
    /// `0` chances never wins, and `chances` at or above `out_of` always wins.
    #[inline]
    pub const fn odds(chances: u32, out_of: u32) -> Self {
        Self { chances, out_of }
    }

    /// Draws once, returning whether it won.
    ///
    /// A draw that can't get random bytes loses.
    pub fn draw(&self) -> bool {
        if self.chances == 0 || self.out_of == 0 {
            return false;
        }
        if self.chances >= self.out_of {
            return true;
        }
        let mut bytes = [0; 4];
        if crate::crypt::fill(&mut bytes).is_err() {
            return false;
        }
        // The slight bias of a 32-bit modulo doesn't matter for a lottery.
        u32::from_le_bytes(bytes) % self.out_of < self.chances
    }
}

/// `SESSION_LIFETIME`: whole minutes, or a duration with a unit.
struct Lifetime(SignedDuration);

impl FromEnv for Lifetime {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        let value = value.trim();
        match value.parse::<u64>() {
            Ok(minutes) => minutes
                .checked_mul(60)
                .and_then(|seconds| i64::try_from(seconds).ok())
                .map(|seconds| Self(SignedDuration::from_secs(seconds)))
                .ok_or_else(|| ValueError::new("the lifetime is too long")),
            Err(_) => SignedDuration::from_env(value)
                .map(Self)
                .map_err(|_| ValueError::expected("minutes, such as `120`, or a duration such as `2h`")),
        }
    }
}

/// `SESSION_SAME_SITE`: `lax`, `strict`, or `none`.
struct CookieSameSite(SameSite);

impl FromEnv for CookieSameSite {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        Ok(Self(match value.trim().to_ascii_lowercase().as_str() {
            "lax" => SameSite::Lax,
            "strict" => SameSite::Strict,
            "none" => SameSite::None,
            _ => return Err(ValueError::expected("`lax`, `strict`, or `none`")),
        }))
    }
}

/// Turns an application name into a cookie name part: `My App!` becomes `my_app`.
fn slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    for character in name.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if character.is_ascii() && !slug.is_empty() && !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let trimmed = slug.trim_end_matches('_');
    if trimmed.is_empty() {
        "kavi".to_owned()
    } else {
        trimmed.to_owned()
    }
}
