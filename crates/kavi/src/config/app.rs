//! The framework's own `app` section and the application's paths.

use std::{
    fmt,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use http::Uri;
use jiff::SignedDuration;

use super::{FieldSpec, FromEnv, Loader, Section, ValueError};

/// The application's identity, environment, and process settings.
///
/// Every application loads it; there is nothing to declare. Inject it as
/// `&AppConfig`, or read it with `kavi::config::<AppConfig>()`.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | [`name`](Self::name) | `APP_NAME` | `Kavi` |
/// | [`env`](Self::env) | `APP_ENV` | `production` |
/// | [`debug`](Self::debug) | `APP_DEBUG` | `false` |
/// | [`url`](Self::url) | `APP_URL` | `http://localhost:8000` |
/// | [`base_path`](Self::base_path) | `APP_BASE_PATH` | the working directory |
/// | [`workers`](Self::workers) | `APP_WORKERS` | one per available core |
/// | [`shutdown_timeout`](Self::shutdown_timeout) | `APP_SHUTDOWN_TIMEOUT` | `20s` |
/// | [`key`](Self::key) | `APP_KEY` | none |
/// | [`previous_keys`](Self::previous_keys) | `APP_PREVIOUS_KEYS` | none |
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AppConfig {
    /// The application's name, for logs and pages.
    pub name: String,
    /// The environment the application runs in.
    pub env: AppEnvironment,
    /// Whether failures show debugging details. Never enable it in production.
    pub debug: bool,
    /// The application's public URL, for links built outside a request.
    pub url: Uri,
    /// The directory holding `.env`, `public`, `storage`, and the other
    /// application directories.
    ///
    /// The `.env` file is read from this directory, so set `APP_BASE_PATH` in
    /// the process environment, not in `.env`.
    pub base_path: PathBuf,
    /// How many worker threads serve the application, or `None` for one per
    /// available core.
    pub workers: Option<NonZeroUsize>,
    /// How long hosts may finish in-flight work after a stop signal.
    pub shutdown_timeout: SignedDuration,
    /// The key that encrypts the session and other values, written as
    /// `base64:` followed by 32 base64-encoded bytes.
    pub key: Option<AppKey>,
    /// Keys that encrypted values before [`key`](Self::key) replaced them,
    /// separated by commas, so those values can still be decrypted.
    pub previous_keys: Vec<AppKey>,
}

impl AppConfig {
    /// Returns the path of `relative` under the base directory.
    pub fn base_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.base_path.join(relative)
    }

    /// Returns the path of `relative` under `storage/`, for files the application writes.
    pub fn storage_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.base_path.join("storage").join(relative)
    }

    /// Returns the path of `relative` under `public/`, for files served as they are.
    pub fn public_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.base_path.join("public").join(relative)
    }

    /// Returns the path of `relative` under `resources/`, for views and frontend sources.
    pub fn resources_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.base_path.join("resources").join(relative)
    }

    /// Returns the path of `relative` under `database/`, for migrations and seeders.
    pub fn database_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.base_path.join("database").join(relative)
    }

    /// Returns how many workers to start: the configured count, or one per available core.
    pub fn worker_count(&self) -> NonZeroUsize {
        self.workers
            .unwrap_or_else(|| std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN))
    }
}

impl Section for AppConfig {
    fn load(loader: &mut Loader<'_>) -> Option<Self> {
        let name = loader.field::<String>(FieldSpec::new("APP_NAME").default("Kavi"));
        let env = loader.field::<AppEnvironment>(FieldSpec::new("APP_ENV").default("production"));
        let debug = loader.field::<bool>(FieldSpec::new("APP_DEBUG").default("false"));
        let url = loader.field::<Uri>(FieldSpec::new("APP_URL").default("http://localhost:8000"));
        let base_path = loader.field::<Option<PathBuf>>(FieldSpec::new("APP_BASE_PATH"));
        let workers = loader.field::<Option<NonZeroUsize>>(FieldSpec::new("APP_WORKERS"));
        let shutdown_timeout = loader.field::<SignedDuration>(FieldSpec::new("APP_SHUTDOWN_TIMEOUT").default("20s"));
        let key = loader.field::<Option<AppKey>>(FieldSpec::new("APP_KEY"));
        let previous_keys = loader.field::<Vec<AppKey>>(FieldSpec::new("APP_PREVIOUS_KEYS").default(""));
        let url = url.filter(|url| {
            let absolute = url.scheme().is_some() && url.authority().is_some();
            if !absolute {
                loader.invalid("APP_URL", "expected an absolute URL such as `https://example.com`");
            }
            absolute
        });
        Some(Self {
            name: name?,
            env: env?,
            debug: debug?,
            url: url?,
            base_path: base_path?.unwrap_or_else(default_base_path),
            workers: workers?,
            shutdown_timeout: shutdown_timeout?,
            key: key?,
            previous_keys: previous_keys?,
        })
    }
}

/// An application encryption key: 32 bytes, written as `base64:` and their
/// base64 encoding.
///
/// `Debug` never shows the bytes. Read them with [`Self::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct AppKey([u8; AppKey::LENGTH]);

impl AppKey {
    /// How many bytes a key holds.
    pub const LENGTH: usize = 32;

    /// Wraps 32 key bytes.
    #[inline]
    pub const fn new(bytes: [u8; Self::LENGTH]) -> Self {
        Self(bytes)
    }

    /// Returns the key's bytes.
    #[inline]
    pub fn expose(&self) -> &[u8; Self::LENGTH] {
        &self.0
    }

    /// Returns the key as `APP_KEY` spells it: `base64:` and the encoded bytes.
    pub fn encode(&self) -> String {
        use base64::Engine;
        format!("base64:{}", base64::engine::general_purpose::STANDARD.encode(self.0))
    }
}

impl fmt::Debug for AppKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AppKey([redacted])")
    }
}

impl FromEnv for AppKey {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        use base64::Engine;
        let expected = || ValueError::expected("`base64:` followed by 32 base64-encoded bytes");
        let encoded = value.trim().strip_prefix("base64:").ok_or_else(expected)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| expected())?;
        let bytes = <[u8; Self::LENGTH]>::try_from(bytes).map_err(|_| expected())?;
        Ok(Self(bytes))
    }
}

/// The base directory when `APP_BASE_PATH` is unset: the working directory.
pub(crate) fn default_base_path() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// The environment an application runs in, read from `APP_ENV`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AppEnvironment {
    /// A developer's machine.
    Local,
    /// The test suite.
    Testing,
    /// A pre-production deployment.
    Staging,
    /// The live application. The default when `APP_ENV` is unset.
    Production,
    /// Any other name.
    Other(String),
}

impl AppEnvironment {
    /// Returns the environment's name, as `APP_ENV` spells it.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Testing => "testing",
            Self::Staging => "staging",
            Self::Production => "production",
            Self::Other(name) => name,
        }
    }

    /// Returns whether this is the `local` environment.
    #[inline]
    pub fn is_local(&self) -> bool {
        *self == Self::Local
    }

    /// Returns whether this is the `testing` environment.
    #[inline]
    pub fn is_testing(&self) -> bool {
        *self == Self::Testing
    }

    /// Returns whether this is the `production` environment.
    #[inline]
    pub fn is_production(&self) -> bool {
        *self == Self::Production
    }
}

impl fmt::Display for AppEnvironment {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromEnv for AppEnvironment {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        let value = value.trim();
        Ok(match value.to_ascii_lowercase().as_str() {
            "" => {
                return Err(ValueError::expected(
                    "an environment name such as `local` or `production`",
                ));
            }
            "local" => Self::Local,
            "testing" => Self::Testing,
            "staging" => Self::Staging,
            "production" => Self::Production,
            _ => Self::Other(value.to_owned()),
        })
    }
}

/// Paths under the application's base directory, read through the current unit of work.
///
/// These are ambient forms of the [`AppConfig`] path methods, for code that
/// can't take `&AppConfig` as a parameter.
pub mod paths {
    use std::path::{Path, PathBuf};

    use super::AppConfig;
    use crate::Error;

    fn app() -> Result<crate::services::ServiceRef<AppConfig>, Error> {
        super::super::section::<AppConfig>()
    }

    /// Returns the path of `relative` under the base directory.
    ///
    /// # Errors
    /// Returns an error outside every unit of work.
    pub fn base(relative: impl AsRef<Path>) -> Result<PathBuf, Error> {
        Ok(app()?.base_path(relative))
    }

    /// Returns the path of `relative` under `storage/`.
    ///
    /// # Errors
    /// Returns an error outside every unit of work.
    pub fn storage(relative: impl AsRef<Path>) -> Result<PathBuf, Error> {
        Ok(app()?.storage_path(relative))
    }

    /// Returns the path of `relative` under `public/`.
    ///
    /// # Errors
    /// Returns an error outside every unit of work.
    pub fn public(relative: impl AsRef<Path>) -> Result<PathBuf, Error> {
        Ok(app()?.public_path(relative))
    }

    /// Returns the path of `relative` under `resources/`.
    ///
    /// # Errors
    /// Returns an error outside every unit of work.
    pub fn resources(relative: impl AsRef<Path>) -> Result<PathBuf, Error> {
        Ok(app()?.resources_path(relative))
    }

    /// Returns the path of `relative` under `database/`.
    ///
    /// # Errors
    /// Returns an error outside every unit of work.
    pub fn database(relative: impl AsRef<Path>) -> Result<PathBuf, Error> {
        Ok(app()?.database_path(relative))
    }
}
