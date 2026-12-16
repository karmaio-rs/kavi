//! How channels write each line: text and JSON, with the context of the work
//! the line belongs to.

use std::fmt;

use serde_json::{Map, Value};
use tracing::{Event, Metadata, Subscriber};
use tracing_log::NormalizeEvent;
use tracing_subscriber::{
    field::{RecordFields, VisitOutput},
    fmt::{
        FmtContext, FormatEvent, FormatFields, FormattedFields,
        format::{DefaultVisitor, JsonVisitor, Writer},
    },
    registry::LookupSpan,
};

use super::REQUEST_TARGET;
use crate::{context::Context, errors};

/// Writes a line's time as RFC 3339 in UTC, to the microsecond.
fn now() -> impl fmt::Display {
    jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%S%.6fZ")
}

/// The text format: `fmt`'s line, with the request this line belongs to as
/// its first span and the context's values after the line's own fields.
pub(super) struct TextLine<F> {
    pub(super) format: F,
    pub(super) ansi: bool,
    /// Whether request lines are written compactly, as on a local terminal.
    pub(super) compact_requests: bool,
}

impl<S, N, F> FormatEvent<S, N> for TextLine<F>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
    N: for<'writer> FormatFields<'writer> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(&self, ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        if self.compact_requests && is_request_line(event.metadata()) {
            let mut message = Message(String::new());
            event.record(&mut message);
            return write_request_line(writer, &message.0, self.ansi);
        }

        let context = crate::context::installed();
        let request = context.as_deref().filter(|context| context.is_request());
        let values = context
            .as_deref()
            .is_some_and(|context| context.with_values(crate::context::Values::has_logged));
        if request.is_none() && !values {
            return self.format.format_event(ctx, writer, event);
        }

        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let ansi = self.ansi;
        styled(&mut writer, ansi, "2", now())?;
        writer.write_char(' ')?;
        let level = *metadata.level();
        let color = match level {
            tracing::Level::TRACE => "35",
            tracing::Level::DEBUG => "34",
            tracing::Level::INFO => "32",
            tracing::Level::WARN => "33",
            tracing::Level::ERROR => "31",
        };
        styled(&mut writer, ansi, color, format_args!("{level:>5}"))?;
        writer.write_char(' ')?;

        let mut saw_span = false;
        if let Some(request) = request {
            write_request_span(&mut writer, request, ansi)?;
            saw_span = true;
        }
        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                styled(&mut writer, ansi, "1", span.name())?;
                let extensions = span.extensions();
                if let Some(fields) = extensions.get::<FormattedFields<N>>()
                    && !fields.is_empty()
                {
                    styled(&mut writer, ansi, "1", '{')?;
                    write!(writer, "{fields}")?;
                    styled(&mut writer, ansi, "1", '}')?;
                }
                styled(&mut writer, ansi, "2", ':')?;
                saw_span = true;
            }
        }
        if saw_span {
            writer.write_char(' ')?;
        }
        styled(&mut writer, ansi, "2", format_args!("{}:", metadata.target()))?;
        writer.write_char(' ')?;
        ctx.format_fields(writer.by_ref(), event)?;

        if let Some(context) = context.as_deref() {
            context.with_values(|values| {
                for (key, value) in values.logged() {
                    writer.write_char(' ')?;
                    if key.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) {
                        write_field(&mut writer, ansi, key, value)?;
                    } else {
                        let key = serde_json::to_string(key).map_err(|_| fmt::Error)?;
                        write_field(&mut writer, ansi, &key, value)?;
                    }
                }
                Ok::<(), fmt::Error>(())
            })?;
        }
        writeln!(writer)
    }
}

/// Writes `text` in the ANSI style `code`, such as `2` for dim, when `ansi` is on.
fn styled(writer: &mut Writer<'_>, ansi: bool, code: &str, text: impl fmt::Display) -> fmt::Result {
    if ansi {
        write!(writer, "\x1b[{code}m{text}\x1b[0m")
    } else {
        write!(writer, "{text}")
    }
}

fn write_field(writer: &mut Writer<'_>, ansi: bool, key: &str, value: impl fmt::Display) -> fmt::Result {
    styled(writer, ansi, "3", key)?;
    styled(writer, ansi, "2", '=')?;
    write!(writer, "{value}")
}

fn write_request_span(writer: &mut Writer<'_>, context: &Context, ansi: bool) -> fmt::Result {
    let Some(request) = context.request() else {
        return Ok(());
    };
    styled(writer, ansi, "1", "request{")?;
    let id = context.request_id();
    let route = context.route();
    let ip = request.ip().map(|ip| ip.to_string());
    let fields = [
        id.as_deref().map(|id| ("id", id)),
        ip.as_deref().map(|ip| ("ip", ip)),
        Some(("method", request.method().as_str())),
        Some(("path", request.uri().path())),
        route.as_ref().map(|route| ("route", route.pattern().as_str())),
    ];
    for (index, (key, value)) in fields.into_iter().flatten().enumerate() {
        if index > 0 {
            writer.write_char(' ')?;
        }
        write_field(writer, ansi, key, format_args!("{value:?}"))?;
    }
    styled(writer, ansi, "1", '}')?;
    styled(writer, ansi, "2", ':')
}

fn is_request_line(metadata: &Metadata<'_>) -> bool {
    metadata.target() == REQUEST_TARGET
        && metadata.is_event()
        && matches!(*metadata.level(), tracing::Level::INFO | tracing::Level::DEBUG)
        && metadata.fields().field("status").is_some()
        && metadata.fields().field("duration_ms").is_some()
}

/// Writes a request line, `GET /path 200 1.2ms`, as `GET     200  /path  1.2ms`.
fn write_request_line(mut writer: Writer<'_>, message: &str, ansi: bool) -> fmt::Result {
    let mut parts = message.rsplitn(3, ' ');
    let (Some(duration), Some(status), Some(request)) = (parts.next(), parts.next(), parts.next()) else {
        return writeln!(writer, "{message}");
    };
    let Some((method, path)) = request.split_once(' ') else {
        return writeln!(writer, "{message}");
    };
    let tone = match status.as_bytes() {
        [b'2', _, _] => Some("32"),
        [b'3', _, _] => Some("36"),
        [b'4', _, _] => Some("33"),
        [b'5', _, _] => Some("31"),
        _ => None,
    };
    styled(&mut writer, ansi, "35", format_args!("{method:<7}"))?;
    writer.write_char(' ')?;
    match tone {
        Some(tone) => styled(&mut writer, ansi, tone, status)?,
        None => writer.write_str(status)?,
    }
    write!(writer, "  {path}  ")?;
    styled(&mut writer, ansi, "2", duration)?;
    writeln!(writer)
}

/// The message of an event.
struct Message(String);

impl tracing::field::Visit for Message {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            value.clone_into(&mut self.0);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// How a text channel formats fields: as `fmt`'s default does, without the
/// [OpenTelemetry fields](is_telemetry_field), and as a type of its own.
///
/// Layers whose field formats have the same type share each span's formatted
/// fields, and each of those layers appends a field recorded later to the
/// shared fields, so the field would appear once for every channel. Each
/// destination therefore has its own type, and a destination may have only
/// one channel.
pub(super) struct ChannelFields<const CHANNEL: usize>;

impl<'writer, const CHANNEL: usize> FormatFields<'writer> for ChannelFields<CHANNEL> {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        let mut visitor = DefaultVisitor::new(writer, true);
        fields.record(&mut WithoutTelemetry(&mut Quoted(&mut visitor)));
        visitor.finish()
    }

    fn add_fields(
        &self,
        current: &'writer mut FormattedFields<Self>,
        fields: &tracing::span::Record<'_>,
    ) -> fmt::Result {
        let is_empty = current.fields.is_empty();
        let mut visitor = DefaultVisitor::new(current.as_writer(), is_empty);
        fields.record(&mut WithoutTelemetry(&mut Quoted(&mut visitor)));
        visitor.finish()
    }
}

/// Quotes a `%` or `?` value when it's empty or has a space or `=`, as
/// `step="charge card"`, so every `key=value` pair parses back. `fmt` already
/// quotes plain strings and leaves these bare. A value that's already quoted,
/// or a list or object, stays as it is.
struct Quoted<'a, V>(&'a mut V);

// Numbers, booleans, and bytes reach `record_debug` through `Visit`'s
// defaults, and never need quotes.
impl<V: tracing::field::Visit> tracing::field::Visit for Quoted<'_, V> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.record_str(field, value);
    }

    fn record_error(&mut self, field: &tracing::field::Field, value: &(dyn std::error::Error + 'static)) {
        self.0.record_error(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            return self.0.record_debug(field, value);
        }
        let text = format!("{value:?}");
        let structured = text.starts_with(['"', '[', '{']);
        if !structured && (text.is_empty() || text.contains(|c: char| c.is_whitespace() || c == '=')) {
            self.0.record_str(field, &text);
        } else {
            self.0.record_debug(field, &format_args!("{text}"));
        }
    }
}

/// How a JSON channel formats a span's fields: as one JSON object.
pub(super) struct JsonFields;

impl<'writer> FormatFields<'writer> for JsonFields {
    fn format_fields<R: RecordFields>(&self, mut writer: Writer<'writer>, fields: R) -> fmt::Result {
        let mut object = String::new();
        let mut visitor = JsonVisitor::new(&mut object);
        fields.record(&mut WithoutTelemetry(&mut visitor));
        visitor.finish()?;
        writer.write_str(&object)
    }

    fn add_fields(
        &self,
        current: &'writer mut FormattedFields<Self>,
        fields: &tracing::span::Record<'_>,
    ) -> fmt::Result {
        let mut added = String::new();
        self.format_fields(Writer::new(&mut added), fields)?;
        if added == "{}" {
            return Ok(());
        }
        if current.fields.is_empty() {
            current.fields = added;
            return Ok(());
        }
        let parse = |object: &str| serde_json::from_str::<Map<String, Value>>(object);
        let mut object = parse(&current.fields).map_err(|_| fmt::Error)?;
        object.extend(parse(&added).map_err(|_| fmt::Error)?);
        current.fields = serde_json::to_string(&object).map_err(|_| fmt::Error)?;
        Ok(())
    }
}

/// How a framework work span maps onto a top-level JSON object.
#[allow(
    dead_code,
    reason = "commands, jobs, and scheduled tasks add rows in their own chapters"
)]
pub(super) struct WorkSpan {
    target: &'static str,
    span: &'static str,
    /// The JSON object the span's fields go under.
    object: &'static str,
    /// The field that names the work, written as the object's `name`.
    name_field: Option<&'static str>,
}

/// The framework's work spans. The request isn't one: its details come from
/// its context, so it costs no span. Commands, jobs, and scheduled tasks add
/// their rows in their own chapters.
const WORK_SPANS: &[WorkSpan] = &[];

/// Returns the work span `metadata` describes, if it is one.
pub(super) fn work_span(metadata: &Metadata<'_>) -> Option<&'static WorkSpan> {
    WORK_SPANS
        .iter()
        .find(|work| work.target == metadata.target() && work.span == metadata.name())
}

/// The JSON format: one object per line.
///
/// ```json
/// {"time":"2026-12-16T01:34:45.210307Z","level":"error","message":"…","target":"kavi::errors",
///  "error":{"type":"…","location":"src/http/reports.rs:10:13","causes":["…"]},
///  "request":{"id":"…","method":"GET","path":"/reports","route":"/reports"},
///  "fields":{"order_id":7},"context":{"tenant":"acme"}}
/// ```
///
/// The level is `trace`, `debug`, `info`, `warning`, or `error`. A reported
/// error's type, location, and causes are its `error`. Each framework work
/// span is an object of its own, and the line's other spans are in `spans`,
/// by name. The line's own fields are its `fields`, and the context's logged
/// values are its `context`. Empty objects are left out.
pub(super) struct JsonLine;

impl<S, N> FormatEvent<S, N> for JsonLine
where
    S: Subscriber + for<'span> LookupSpan<'span>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn format_event(&self, ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let level = match *metadata.level() {
            tracing::Level::TRACE => "trace",
            tracing::Level::DEBUG => "debug",
            tracing::Level::INFO => "info",
            tracing::Level::WARN => "warning",
            tracing::Level::ERROR => "error",
        };

        let mut fields = event_fields(event);
        let message = fields.remove("message").unwrap_or_else(|| Value::String(String::new()));
        let mut error = Map::new();
        if metadata.target() == errors::TARGET {
            for key in ["type", "location", "causes"] {
                if let Some(value) = fields.remove(key) {
                    error.insert(key.into(), value);
                }
            }
        }

        // Keys keep this order, which `Map` would sort.
        let mut line = Line(Vec::with_capacity(10));
        line.insert("time", now().to_string().into());
        line.insert("level", level.into());
        line.insert("message", message);
        line.insert("target", metadata.target().into());
        if !error.is_empty() {
            line.insert("error", error.into());
        }

        let context = crate::context::installed();
        if let Some(context) = context.as_deref()
            && let Some(request) = context.request()
        {
            let mut work = Map::new();
            if let Some(id) = context.request_id() {
                work.insert("id".into(), (*id).into());
            }
            if let Some(ip) = request.ip() {
                work.insert("ip".into(), ip.to_string().into());
            }
            work.insert("method".into(), request.method().as_str().into());
            work.insert("path".into(), request.uri().path().into());
            if let Some(route) = context.route() {
                work.insert("route".into(), route.pattern().as_str().into());
            }
            line.insert("request", work.into());
        }

        let mut spans = Map::new();
        for span in ctx.event_scope().into_iter().flat_map(|scope| scope.from_root()) {
            let mut span_fields = span
                .extensions()
                .get::<FormattedFields<N>>()
                .and_then(|fields| serde_json::from_str::<Map<String, Value>>(fields).ok())
                .unwrap_or_default();
            let Some(spec) = work_span(span.metadata()) else {
                spans.insert(span.name().to_owned(), Value::Object(span_fields));
                continue;
            };
            let mut work = Map::new();
            if let Some(value) = spec.name_field.and_then(|field| span_fields.remove(field)) {
                work.insert("name".into(), value);
            }
            work.extend(span_fields);
            line.insert(spec.object, work.into());
        }
        if !spans.is_empty() {
            line.insert("spans", spans.into());
        }
        if !fields.is_empty() {
            line.insert("fields", fields.into());
        }
        if let Some(context) = context.as_deref() {
            let values: Map<String, Value> = context.with_values(|values| {
                values
                    .logged()
                    .map(|(key, value)| (key.to_owned(), value.clone()))
                    .collect()
            });
            if !values.is_empty() {
                line.insert("context", values.into());
            }
        }
        line.write(&mut writer)
    }
}

/// A JSON object whose keys keep the order they were inserted in.
struct Line(Vec<(&'static str, Value)>);

impl Line {
    fn insert(&mut self, key: &'static str, value: Value) {
        self.0.push((key, value));
    }

    fn write(&self, writer: &mut Writer<'_>) -> fmt::Result {
        writer.write_char('{')?;
        for (index, (key, value)) in self.0.iter().enumerate() {
            if index > 0 {
                writer.write_char(',')?;
            }
            write!(writer, "{}:{value}", Value::from(*key))?;
        }
        writer.write_str("}\n")
    }
}

/// The event's message and fields, as JSON values. A reported error's
/// `causes`, which its field carries as JSON text, are a list.
fn event_fields(event: &Event<'_>) -> Map<String, Value> {
    let mut fields = EventFields(Map::new());
    event.record(&mut fields);
    if event.metadata().target() == errors::TARGET
        && let Some(causes) = fields.0.get_mut("causes")
        && let Some(list) = causes.as_str().and_then(|text| serde_json::from_str(text).ok())
    {
        *causes = list;
    }
    fields.0
}

struct EventFields(Map<String, Value>);

impl EventFields {
    fn insert(&mut self, field: &tracing::field::Field, value: Value) {
        let name = field.name();
        // A record from the `log` crate carries its metadata as fields, which
        // the line already has.
        if name.starts_with("log.") {
            return;
        }
        self.0.insert(name.strip_prefix("r#").unwrap_or(name).to_owned(), value);
    }
}

impl tracing::field::Visit for EventFields {
    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.insert(field, value.into());
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.insert(field, value.into());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.insert(field, value.into());
    }

    fn record_i128(&mut self, field: &tracing::field::Field, value: i128) {
        self.insert(
            field,
            serde_json::to_value(value).unwrap_or_else(|_| value.to_string().into()),
        );
    }

    fn record_u128(&mut self, field: &tracing::field::Field, value: u128) {
        self.insert(
            field,
            serde_json::to_value(value).unwrap_or_else(|_| value.to_string().into()),
        );
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.insert(field, value.into());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.insert(field, value.into());
    }

    fn record_error(&mut self, field: &tracing::field::Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, value.to_string().into());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.insert(field, format!("{value:?}").into());
    }
}

/// Leaves out the fields spans carry only for OpenTelemetry.
struct WithoutTelemetry<'a, V>(&'a mut V);

impl<V: tracing::field::Visit> tracing::field::Visit for WithoutTelemetry<'_, V> {
    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        if !is_telemetry_field(field.name()) {
            self.0.record_f64(field, value);
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        if !is_telemetry_field(field.name()) {
            self.0.record_i64(field, value);
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if !is_telemetry_field(field.name()) {
            self.0.record_u64(field, value);
        }
    }

    fn record_i128(&mut self, field: &tracing::field::Field, value: i128) {
        if !is_telemetry_field(field.name()) {
            self.0.record_i128(field, value);
        }
    }

    fn record_u128(&mut self, field: &tracing::field::Field, value: u128) {
        if !is_telemetry_field(field.name()) {
            self.0.record_u128(field, value);
        }
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        if !is_telemetry_field(field.name()) {
            self.0.record_bool(field, value);
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if !is_telemetry_field(field.name()) {
            self.0.record_str(field, value);
        }
    }

    fn record_bytes(&mut self, field: &tracing::field::Field, value: &[u8]) {
        if !is_telemetry_field(field.name()) {
            self.0.record_bytes(field, value);
        }
    }

    fn record_error(&mut self, field: &tracing::field::Field, value: &(dyn std::error::Error + 'static)) {
        if !is_telemetry_field(field.name()) {
            self.0.record_error(field, value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if !is_telemetry_field(field.name()) {
            self.0.record_debug(field, value);
        }
    }
}

fn is_telemetry_field(name: &str) -> bool {
    name.starts_with("otel.")
        || matches!(
            name,
            "http.request.method"
                | "http.request.method_original"
                | "http.route"
                | "http.response.status_code"
                | "url.path"
                | "url.scheme"
        )
}
