//! The `logging` config section: levels, formats, and channels.

use std::{fmt, path::PathBuf, str::FromStr};

use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

use crate::config::{FieldSpec, FromEnv, Loader, Section, ValueError};

/// Where the application writes its log lines, and which ones.
///
/// Every application loads it; there is nothing to declare. The variables:
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | [`level`](Self::level) | `RUST_LOG`, else `LOG_LEVEL` | `info` |
/// | [`format`](Self::format) | `LOG_FORMAT` | `text` |
/// | [`channels`](Self::channels) | `LOG_CHANNEL` | `stderr` |
/// | a channel's own level | `LOG_STDERR_LEVEL`, `LOG_STDOUT_LEVEL`, `LOG_DAILY_LEVEL` | [`level`](Self::level) |
/// | [`days`](Self::days) | `LOG_DAILY_DAYS` | `14` |
/// | [`dependency_level`](Self::dependency_level) | `LOG_DEPENDENCY_LEVEL` | `info` |
///
/// A level is a [`tracing_subscriber::EnvFilter`] directive, such as
/// `info,app=debug,kavi::request=debug`. The syslog names `notice`,
/// `warning`, `critical`, `alert`, and `emergency` map to their closest
/// level, and `off` disables logging. `RUST_LOG` wins over `LOG_LEVEL`.
/// `LOG_CHANNEL` lists `stderr`, `stdout`, and `daily`, separated by commas.
/// An invalid value stops startup.
///
/// Lines from dependencies, the crates Cargo builds from the registry or a
/// git checkout, are also capped at `LOG_DEPENDENCY_LEVEL`, so
/// `LOG_LEVEL=debug` debugs the application and Kavi without every driver's
/// lines. A target named in a level, as in `LOG_LEVEL=info,sqlx=debug`, is
/// never capped. Kavi's own `kavi::` lines and path or workspace crates are
/// never dependencies.
///
/// To give channels formats of their own, build the section in code. Channels
/// built in code replace `LOG_CHANNEL` and the per-channel levels:
///
/// ```rust
/// use kavi::Application;
/// use kavi::logging::{LogChannel, LogFormat, Logging};
///
/// let configuration = Application::configure().with_config(|sections| {
///     sections.compute(|loader| {
///         Some(Logging {
///             channels: vec![
///                 LogChannel::stderr(),
///                 LogChannel::daily().level("warn").format(LogFormat::Json),
///             ],
///             ..Logging::load(loader)?
///         })
///     });
/// });
/// ```
#[derive(Clone, Debug)]
pub struct Logging {
    /// The level every channel writes at, unless the channel has its own.
    pub level: LogLevel,
    /// The format every channel writes in, unless the channel has its own.
    pub format: LogFormat,
    /// The channels written to. Each destination may appear once.
    pub channels: Vec<LogChannel>,
    /// The directory of the `daily` channel's files, under the base path
    /// unless absolute. Defaults to `storage/logs`.
    pub path: PathBuf,
    /// The start of the `daily` channel's file names, as in
    /// `kavi.2026-12-16.log`. Defaults to `kavi`.
    pub prefix: String,
    /// How many of the `daily` channel's files are kept, or `0` to keep all.
    pub days: usize,
    /// The most detailed level dependencies' lines are written at, unless a
    /// channel's level names their target.
    pub dependency_level: LevelFilter,
}

impl Logging {
    /// Loads the section from its variables, recording each problem.
    ///
    /// Call it from a section built in code to keep the variables' values for
    /// the fields the code doesn't set.
    pub fn load(loader: &mut Loader<'_>) -> Option<Self> {
        let rust_log = loader.field::<Option<LogLevel>>(FieldSpec::new("RUST_LOG"));
        let level = loader.field::<LogLevel>(FieldSpec::new("LOG_LEVEL").default("info"));
        let format = loader.field::<LogFormat>(FieldSpec::new("LOG_FORMAT").default("text"));
        let destinations = loader.field::<Vec<Destination>>(FieldSpec::new("LOG_CHANNEL").default("stderr"));
        let levels = [
            (
                Destination::Stderr,
                loader.field::<Option<LogLevel>>(FieldSpec::new("LOG_STDERR_LEVEL")),
            ),
            (
                Destination::Stdout,
                loader.field::<Option<LogLevel>>(FieldSpec::new("LOG_STDOUT_LEVEL")),
            ),
            (
                Destination::Daily,
                loader.field::<Option<LogLevel>>(FieldSpec::new("LOG_DAILY_LEVEL")),
            ),
        ];
        let days = loader.field::<usize>(FieldSpec::new("LOG_DAILY_DAYS").default("14"));
        let dependency_level = loader.field::<LevelFilter>(FieldSpec::new("LOG_DEPENDENCY_LEVEL").default("info"));

        let destinations = destinations.filter(|destinations| {
            if destinations.is_empty() {
                loader.invalid("LOG_CHANNEL", "expected at least one channel, such as `stderr`");
                return false;
            }
            let unique = destinations
                .iter()
                .enumerate()
                .all(|(index, destination)| !destinations[..index].contains(destination));
            if !unique {
                loader.invalid("LOG_CHANNEL", "each channel may be listed once");
            }
            unique
        })?;
        let mut channels = Vec::with_capacity(destinations.len());
        for destination in destinations {
            let (_, level) = levels
                .iter()
                .find(|(candidate, _)| *candidate == destination)
                .expect("every destination has a level variable");
            channels.push(LogChannel {
                destination,
                level: level.clone()?,
                format: None,
            });
        }
        let level = match rust_log? {
            Some(level) => level,
            None => level?,
        };
        Some(Self {
            level,
            format: format?,
            channels,
            path: PathBuf::from("storage/logs"),
            prefix: "kavi".to_owned(),
            days: days?,
            dependency_level: dependency_level?,
        })
    }
}

impl Section for Logging {
    #[inline]
    fn load(loader: &mut Loader<'_>) -> Option<Self> {
        Self::load(loader)
    }
}

/// A level filter in [`tracing_subscriber::EnvFilter`] syntax, such as
/// `info` or `warn,app=debug`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLevel(String);

impl LogLevel {
    /// Parses a level filter, mapping syslog level names to their closest
    /// `tracing` level.
    ///
    /// # Errors
    /// Returns why the filter is invalid.
    pub fn parse(filter: &str) -> Result<Self, ValueError> {
        let normalized = normalize(filter);
        if normalized.is_empty() {
            return Err(ValueError::expected("a level such as `info` or `warn,app=debug`"));
        }
        EnvFilter::builder().parse(&normalized).map_err(|error| {
            ValueError::new(format!("expected a level such as `info` or `warn,app=debug` ({error})"))
        })?;
        Ok(Self(normalized))
    }

    /// Returns the filter's directives.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the targets the filter names, such as `sqlx` in `info,sqlx=debug`.
    pub(crate) fn targets(&self) -> Vec<String> {
        self.0
            .split(',')
            .filter_map(|directive| {
                let target = match directive.rsplit_once('=') {
                    Some((target, _)) => target,
                    None if directive.parse::<LevelFilter>().is_ok() => return None,
                    None => directive,
                };
                let target = target.split('[').next().unwrap_or_default().trim();
                (!target.is_empty()).then(|| target.to_owned())
            })
            .collect()
    }

    /// Builds the filter, or describes why it's invalid.
    pub(crate) fn filter(&self) -> Result<EnvFilter, String> {
        EnvFilter::builder()
            .parse(&self.0)
            .map_err(|error| format!("`{}` isn't a valid level: {error}", self.0))
    }
}

impl Default for LogLevel {
    fn default() -> Self {
        Self("info".to_owned())
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for LogLevel {
    type Err = ValueError;

    #[inline]
    fn from_str(filter: &str) -> Result<Self, Self::Err> {
        Self::parse(filter)
    }
}

impl FromEnv for LogLevel {
    #[inline]
    fn from_env(value: &str) -> Result<Self, ValueError> {
        Self::parse(value)
    }
}

/// Maps syslog level names, alone or after `=` in a directive, to `tracing`'s levels.
fn normalize(filter: &str) -> String {
    filter
        .split(',')
        .map(str::trim)
        .filter(|directive| !directive.is_empty())
        .map(|directive| match directive.rsplit_once('=') {
            Some((target, level)) => format!("{target}={}", level_name(level)),
            None => level_name(directive).to_owned(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn level_name(level: &str) -> &str {
    match level.to_ascii_lowercase().as_str() {
        "notice" => "info",
        "warning" => "warn",
        "critical" | "alert" | "emergency" => "error",
        _ => level,
    }
}

/// A plain level, `trace` through `error`, or `off`; syslog names map to their closest level.
impl FromEnv for LevelFilter {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        level_name(value.trim())
            .parse()
            .map_err(|_| ValueError::expected("`trace`, `debug`, `info`, `warn`, `error`, or `off`"))
    }
}

/// How a channel writes each line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogFormat {
    /// One human-readable line per entry.
    #[default]
    Text,
    /// One JSON object per line, for log collectors.
    Json,
}

impl FromEnv for LogFormat {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            _ => Err(ValueError::expected("`text` or `json`")),
        }
    }
}

/// Where a channel writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Destination {
    /// Standard error, where process managers and containers collect logs.
    Stderr,
    /// Standard output.
    Stdout,
    /// A file per day under [`Logging::path`].
    Daily,
}

impl Destination {
    /// Returns the name `LOG_CHANNEL` uses for the destination.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Stderr => "stderr",
            Self::Stdout => "stdout",
            Self::Daily => "daily",
        }
    }
}

impl FromEnv for Destination {
    fn from_env(value: &str) -> Result<Self, ValueError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stderr" => Ok(Self::Stderr),
            "stdout" => Ok(Self::Stdout),
            "daily" => Ok(Self::Daily),
            _ => Err(ValueError::expected("`stderr`, `stdout`, or `daily`")),
        }
    }
}

/// One destination, optionally with a level and format of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogChannel {
    /// Where the channel writes.
    pub destination: Destination,
    /// The channel's own level, instead of [`Logging::level`].
    pub level: Option<LogLevel>,
    /// The channel's own format, instead of [`Logging::format`].
    pub format: Option<LogFormat>,
}

impl LogChannel {
    /// A channel writing to standard error.
    #[inline]
    pub const fn stderr() -> Self {
        Self::to(Destination::Stderr)
    }

    /// A channel writing to standard output.
    #[inline]
    pub const fn stdout() -> Self {
        Self::to(Destination::Stdout)
    }

    /// A channel writing a file per day.
    #[inline]
    pub const fn daily() -> Self {
        Self::to(Destination::Daily)
    }

    const fn to(destination: Destination) -> Self {
        Self {
            destination,
            level: None,
            format: None,
        }
    }

    /// Gives the channel a level of its own, such as `warn`.
    ///
    /// An invalid level stops startup when logging is installed.
    #[must_use]
    pub fn level(mut self, level: &str) -> Self {
        self.level = Some(LogLevel(normalize(level)));
        self
    }

    /// Gives the channel a format of its own.
    #[must_use]
    pub const fn format(mut self, format: LogFormat) -> Self {
        self.format = Some(format);
        self
    }
}
