//! Installing the process's subscriber from the `logging` section.

use std::{
    fmt,
    io::{self, IsTerminal},
    path::PathBuf,
};

use tracing::{Event, Metadata, Subscriber, level_filters::LevelFilter, span, subscriber::Interest};
use tracing_appender::{
    non_blocking::{NonBlocking, WorkerGuard},
    rolling::{self, Rotation},
};
use tracing_log::{AsLog, AsTrace, NormalizeEvent};
use tracing_subscriber::{
    EnvFilter, Layer, Registry,
    layer::{Context, Filter, SubscriberExt},
    registry::LookupSpan,
};

use super::{
    Destination, LogChannel, LogFormat, Logging, REQUEST_TARGET,
    format::{ChannelFields, JsonFields, JsonLine, TextLine, work_span},
};
use crate::config::{AppConfig, Config};

/// A layer the subscriber sends every event to.
type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;

/// Extra destinations for log lines, alongside the configured channels.
///
/// Each one is a `tracing` [`Layer`], such as an error tracker's. Add them
/// with [`crate::foundation::Configuration::with_logging`], or from a
/// provider's [`crate::service::Provider::logging`]:
///
/// ```rust
/// # fn tracker_layer() -> impl tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync {
/// #     tracing_subscriber::layer::Identity::new()
/// # }
/// use tracing_subscriber::Layer;
/// use tracing_subscriber::filter::LevelFilter;
///
/// let configuration = kavi::Application::configure().with_logging(|logging, _config| {
///     logging.layer(tracker_layer().with_filter(LevelFilter::ERROR));
/// });
/// ```
///
/// A layer receives events at every level, so give it a filter of its own.
#[derive(Default)]
pub struct LogLayers {
    layers: Vec<BoxedLayer>,
}

impl LogLayers {
    /// Sends log lines to `layer` as well as to the configured channels.
    pub fn layer<L>(&mut self, layer: L) -> &mut Self
    where
        L: Layer<Registry> + Send + Sync + 'static,
    {
        self.layers.push(Box::new(layer));
        self
    }
}

impl fmt::Debug for LogLayers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LogLayers")
            .field("layers", &self.layers.len())
            .finish()
    }
}

/// Keeps the channels writing until it's dropped.
///
/// Each channel writes on a thread of its own, and dropping the guard flushes
/// what they still hold. Hold it until the application has stopped.
#[must_use = "log lines stop being written when the guard is dropped"]
pub struct LogGuard {
    _writers: Vec<WorkerGuard>,
}

impl fmt::Debug for LogGuard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("LogGuard").finish_non_exhaustive()
    }
}

/// Why logging couldn't be installed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LoggingError {
    /// A channel's level isn't a valid filter.
    #[error("the `{channel}` channel's level is invalid: {reason}")]
    Level {
        /// The channel.
        channel: &'static str,
        /// Why the level is invalid.
        reason: String,
    },
    /// Two channels write to the same destination.
    #[error("the `{0}` channel is configured more than once")]
    Duplicate(&'static str),
    /// No channel is configured.
    #[error("no log channel is configured")]
    NoChannels,
    /// The `daily` channel's directory can't be written.
    #[error("log files can't be written in `{}`", path.display())]
    Files {
        /// The directory.
        path: PathBuf,
        /// Why the directory can't be written.
        #[source]
        source: rolling::InitError,
    },
}

/// Installs the process's subscriber, unless one is installed already.
///
/// From then on, every `tracing` event from the application and its
/// dependencies is written to each configured channel and sent to `extra`'s
/// layers, records from crates that use `log` are forwarded, and panics the
/// framework catches are logged by the error handler instead of printed.
pub(crate) fn install(config: &Config, extra: LogLayers) -> Result<Option<LogGuard>, LoggingError> {
    if tracing::dispatcher::has_been_set() {
        return Ok(None);
    }
    let logging = config.get::<Logging>().expect("the logging section is always loaded");
    let app = config.get::<AppConfig>().expect("the app section is always loaded");
    if logging.channels.is_empty() {
        return Err(LoggingError::NoChannels);
    }
    let mut layers = Vec::with_capacity(logging.channels.len() + extra.layers.len());
    let mut writers = Vec::with_capacity(logging.channels.len());
    for (index, channel) in logging.channels.iter().enumerate() {
        if logging.channels[..index]
            .iter()
            .any(|earlier| earlier.destination == channel.destination)
        {
            return Err(LoggingError::Duplicate(channel.destination.name()));
        }
        let (writer, guard, ansi) = writer(channel.destination, logging, app)?;
        layers.push(channel_layer(channel, logging, writer, ansi, app.env.is_local())?);
        writers.push(guard);
    }
    layers.extend(extra.layers);

    if tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layers)).is_err() {
        return Ok(None);
    }
    // An application that installed its own `log` logger keeps it.
    if log::set_logger(&LogBridge).is_ok() {
        log::set_max_level(LevelFilter::current().as_log());
    }
    crate::error::install_panic_hook();
    Ok(Some(LogGuard { _writers: writers }))
}

fn writer(
    destination: Destination,
    logging: &Logging,
    app: &AppConfig,
) -> Result<(NonBlocking, WorkerGuard, bool), LoggingError> {
    Ok(match destination {
        Destination::Stderr => {
            let (writer, guard) = tracing_appender::non_blocking(io::stderr());
            (writer, guard, use_ansi(io::stderr().is_terminal()))
        }
        Destination::Stdout => {
            let (writer, guard) = tracing_appender::non_blocking(io::stdout());
            (writer, guard, use_ansi(io::stdout().is_terminal()))
        }
        Destination::Daily => {
            let path = app.base_path(&logging.path);
            let mut files = rolling::Builder::new()
                .rotation(Rotation::DAILY)
                .filename_prefix(&logging.prefix)
                .filename_suffix("log");
            if logging.days > 0 {
                files = files.max_log_files(logging.days);
            }
            let files = files
                .build(&path)
                .map_err(|source| LoggingError::Files { path, source })?;
            let (writer, guard) = tracing_appender::non_blocking(files);
            (writer, guard, false)
        }
    })
}

/// Colors a terminal's lines, unless `NO_COLOR` is set; `FORCE_COLOR` colors
/// any destination, unless it is `0`.
fn use_ansi(is_terminal: bool) -> bool {
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    std::env::var_os("FORCE_COLOR").map_or(is_terminal, |value| value != "0")
}

fn channel_layer(
    channel: &LogChannel,
    logging: &Logging,
    writer: NonBlocking,
    ansi: bool,
    local: bool,
) -> Result<BoxedLayer, LoggingError> {
    let level = channel.level.as_ref().unwrap_or(&logging.level);
    let level = level.filter().map_err(|reason| LoggingError::Level {
        channel: channel.destination.name(),
        reason,
    })?;
    let filter = ChannelFilter {
        targets: channel.level.as_ref().unwrap_or(&logging.level).targets(),
        level,
        dependency_level: logging.dependency_level,
    };
    let layer = tracing_subscriber::fmt::layer().with_writer(writer);

    if channel.format.unwrap_or(logging.format) == LogFormat::Json {
        return Ok(layer
            .fmt_fields(JsonFields)
            .event_format(JsonLine)
            .with_filter(filter)
            .boxed());
    }
    let console = matches!(channel.destination, Destination::Stderr | Destination::Stdout);
    let layer = layer.with_ansi(ansi).event_format(TextLine {
        // The format writes ANSI itself because `TextLine` may write through
        // a buffer that isn't a terminal.
        format: tracing_subscriber::fmt::format().with_ansi(ansi),
        ansi,
        compact_requests: local && console,
    });
    Ok(match channel.destination {
        Destination::Stderr => layer.fmt_fields(ChannelFields::<0>).with_filter(filter).boxed(),
        Destination::Stdout => layer.fmt_fields(ChannelFields::<1>).with_filter(filter).boxed(),
        Destination::Daily => layer.fmt_fields(ChannelFields::<2>).with_filter(filter).boxed(),
    })
}

fn is_request_span(metadata: &Metadata<'_>) -> bool {
    metadata.is_span() && metadata.target() == REQUEST_TARGET && metadata.name() == "request"
}

/// Which lines and spans a channel writes.
///
/// - Its level filter decides first. A work span is kept at any level, so a
///   warning-only channel still names the job a warning came from.
/// - The request's span is never enabled: its details come from its context,
///   so the span costs nothing until a layer that exports it asks for it.
/// - A dependency's line is also capped at the dependency level, unless the
///   level names its target.
/// - A record forwarded from `log` carries its real target and file as fields,
///   so it is decided when it's dispatched, from its normalized metadata.
struct ChannelFilter {
    level: EnvFilter,
    /// The targets the channel's level names, which are never capped.
    targets: Vec<String>,
    dependency_level: LevelFilter,
}

impl ChannelFilter {
    /// Whether the dependency cap lets `metadata` through.
    fn within_cap(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.dependency_level
            || !is_dependency(metadata)
            || self.targets.iter().any(|target| names(target, metadata.target()))
    }
}

impl<S: Subscriber + for<'span> LookupSpan<'span>> Filter<S> for ChannelFilter {
    fn enabled(&self, metadata: &Metadata<'_>, cx: &Context<'_, S>) -> bool {
        if is_request_span(metadata) {
            return false;
        }
        if is_log_record(metadata) {
            return true;
        }
        let work = metadata.is_span() && work_span(metadata).is_some();
        // The level filter runs even for a work span, so it sees every span.
        let level = Filter::<S>::enabled(&self.level, metadata, cx);
        (level || work) && self.within_cap(metadata)
    }

    fn callsite_enabled(&self, metadata: &'static Metadata<'static>) -> Interest {
        if is_request_span(metadata) || (!is_log_record(metadata) && !self.within_cap(metadata)) {
            return Interest::never();
        }
        if is_log_record(metadata) || (metadata.is_span() && work_span(metadata).is_some()) {
            return Interest::sometimes();
        }
        Filter::<S>::callsite_enabled(&self.level, metadata)
    }

    fn event_enabled(&self, event: &Event<'_>, cx: &Context<'_, S>) -> bool {
        if !is_log_record(event.metadata()) {
            return true;
        }
        match event.normalized_metadata() {
            Some(metadata) => Filter::<S>::enabled(&self.level, &metadata, cx) && self.within_cap(&metadata),
            None => true,
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Filter::<S>::max_level_hint(&self.level).map(|level| level.max(LevelFilter::INFO))
    }

    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, cx: Context<'_, S>) {
        self.level.on_new_span(attrs, id, cx);
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, cx: Context<'_, S>) {
        self.level.on_record(id, values, cx);
    }

    fn on_enter(&self, id: &span::Id, cx: Context<'_, S>) {
        self.level.on_enter(id, cx);
    }

    fn on_exit(&self, id: &span::Id, cx: Context<'_, S>) {
        self.level.on_exit(id, cx);
    }

    fn on_close(&self, id: span::Id, cx: Context<'_, S>) {
        self.level.on_close(id, cx);
    }
}

/// Whether `target` is `name` or a module below it.
fn names(name: &str, target: &str) -> bool {
    target
        .strip_prefix(name)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

/// Whether a line comes from a crate Cargo builds from the registry or a git
/// checkout, whose files `file!()` names by their path in Cargo's home.
/// Kavi's own lines never are.
fn is_dependency(metadata: &Metadata<'_>) -> bool {
    if names("kavi", metadata.target()) {
        return false;
    }
    metadata.file().is_some_and(|file| {
        let file = file.replace('\\', "/");
        file.contains("/registry/src/") || file.contains("/git/checkouts/") || file.starts_with("/rustc/")
    })
}

/// Whether a line is a record forwarded from `log`, whose callsite is shared.
fn is_log_record(metadata: &Metadata<'_>) -> bool {
    metadata.target() == "log" && metadata.fields().field("log.target").is_some()
}

/// Sends records from crates that use `log` to the channels.
///
/// tracing-log's own bridge answers `enabled` by asking the subscriber, and
/// each channel's filter records its decision for the next span or event. A
/// `log_enabled!` check has no next event, so the next event whose callsite is
/// always enabled would find those decisions, and the channels that rejected
/// the check would skip it (tokio-rs/tracing#2519). This bridge checks only
/// the level, and lets each record's dispatch run the filters before the event
/// that consumes their decisions.
struct LogBridge;

impl log::Log for LogBridge {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level().as_trace() <= LevelFilter::current()
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            // It dispatches rather than writes, so it never fails.
            let _ = tracing_log::format_trace(record);
        }
    }

    fn flush(&self) {}
}
