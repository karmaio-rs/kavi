//! The `date`, `for_humans`, and `compact_for_humans` filters.

use jiff::{
    RoundMode, Span, SpanRelativeTo, SpanRound, Timestamp, Unit, ZonedDateTime,
    civil::{Date, DateTime},
    fmt::friendly::{Designator, Direction, Spacing, SpanPrinter},
    tz::TimeZone,
};
use minijinja::{
    Error, ErrorKind,
    value::{Kwargs, Value, ValueKind},
};

/// A point in time read from a template value.
enum Moment {
    /// A date with a time, in the timezone it is displayed in.
    Instant(ZonedDateTime),
    /// A date without a time.
    Day(Date),
}

/// Reads a timestamp such as `2026-10-05T14:30:00Z`, a date and time without
/// an offset, a date such as `2026-10-05`, or a Unix timestamp in seconds.
/// A value without an offset is read in `tz`. A missing value is `None`.
fn read(value: &Value, tz: &TimeZone) -> Result<Option<Moment>, Error> {
    let invalid = |reason: String| Error::new(ErrorKind::InvalidOperation, reason);
    match value.kind() {
        ValueKind::Undefined | ValueKind::None => Ok(None),
        ValueKind::Number => {
            let seconds = value
                .as_i64()
                .ok_or_else(|| invalid(format!("`{value}` isn't a Unix timestamp in whole seconds")))?;
            let timestamp = Timestamp::from_second(seconds).map_err(|error| invalid(error.to_string()))?;
            Ok(Some(Moment::Instant(timestamp.to_zoned_datetime(tz.clone()))))
        }
        ValueKind::String => {
            let text = value.as_str().unwrap_or_default().trim();
            // A date-time parser reads `2026-10-05` as midnight, so a bare
            // date is checked first.
            if !text.contains(['T', 't', ' '])
                && let Ok(date) = text.parse::<Date>()
            {
                return Ok(Some(Moment::Day(date)));
            }
            if let Ok(timestamp) = text.parse::<Timestamp>() {
                return Ok(Some(Moment::Instant(timestamp.to_zoned_datetime(tz.clone()))));
            }
            if let Ok(datetime) = text.parse::<DateTime>() {
                let zoned = datetime
                    .to_zoned_datetime(tz.clone())
                    .map_err(|error| invalid(error.to_string()))?;
                return Ok(Some(Moment::Instant(zoned)));
            }
            Err(invalid(format!("`{text}` isn't a date or a timestamp")))
        }
        _ => Err(invalid(format!("a {} isn't a date or a timestamp", value.kind()))),
    }
}

/// The timezone named by `tz=..`, or UTC.
fn timezone(options: &Kwargs) -> Result<TimeZone, Error> {
    let name: Option<&str> = options.get("tz")?;
    match name {
        None => Ok(TimeZone::UTC),
        Some(name) => TimeZone::get(name).map_err(|error| {
            Error::new(
                ErrorKind::InvalidOperation,
                format!("unknown timezone `{name}`: {error}"),
            )
        }),
    }
}

/// `{{ created_at|date }}` renders `October 5, 2026`, and
/// `{{ created_at|date("%b %-d, %H:%M", tz="America/Chicago") }}` uses a
/// format and timezone of its own.
pub(crate) fn date(value: &Value, format: Option<&str>, options: Kwargs) -> Result<Value, Error> {
    let tz = timezone(&options)?;
    options.assert_all_used()?;
    let format = format.unwrap_or("%B %-d, %Y");
    let formatted = match read(value, &tz)? {
        None => return Ok(Value::from(())),
        Some(Moment::Instant(zoned)) => jiff::fmt::strtime::format(format, &zoned),
        Some(Moment::Day(date)) => jiff::fmt::strtime::format(format, date),
    };
    formatted
        .map(Value::from)
        .map_err(|error| Error::new(ErrorKind::InvalidOperation, format!("can't format the date: {error}")))
}

/// `for_humans` renders `3 minutes ago` or `in 2 hours`; `compact` renders
/// `3m ago` or `in 2h`. Only the largest unit is shown, rounded down, and
/// months and years are measured on the calendar. A date without a time is
/// described in days, so today's date is `today`.
pub(crate) fn for_humans(value: &Value, compact: bool) -> Result<Value, Error> {
    let invalid = |error: jiff::Error| Error::new(ErrorKind::InvalidOperation, error.to_string());
    let text = match read(value, &TimeZone::UTC)? {
        None => return Ok(Value::from(())),
        Some(Moment::Instant(then)) => {
            let now = ZonedDateTime::now().with_time_zone(TimeZone::UTC);
            let span = now.until((Unit::Year, &then)).map_err(invalid)?;
            match largest(span, &now, TIME_UNITS).map_err(invalid)? {
                None => "just now".to_owned(),
                Some(span) => describe(&span, compact),
            }
        }
        Some(Moment::Day(date)) => {
            let today = ZonedDateTime::now().with_time_zone(TimeZone::UTC).date();
            let span = today.until((Unit::Year, date)).map_err(invalid)?;
            match largest(span, today, DATE_UNITS).map_err(invalid)? {
                None => "today".to_owned(),
                Some(span) if !compact && span.get_days() == -1 => "yesterday".to_owned(),
                Some(span) if !compact && span.get_days() == 1 => "tomorrow".to_owned(),
                Some(span) => describe(&span, compact),
            }
        }
    };
    Ok(Value::from(text))
}

/// The units a time is described in, largest first.
const TIME_UNITS: &[Unit] = &[
    Unit::Year,
    Unit::Month,
    Unit::Week,
    Unit::Day,
    Unit::Hour,
    Unit::Minute,
    Unit::Second,
];

/// The units a date without a time is described in, largest first.
const DATE_UNITS: &[Unit] = &[Unit::Year, Unit::Month, Unit::Week, Unit::Day];

/// Rounds `span` down to the largest of `units` it holds at least one of,
/// measured from `from`, or returns `None` when it holds none.
fn largest<'a>(
    span: Span,
    from: impl Into<SpanRelativeTo<'a>> + Copy,
    units: &[Unit],
) -> Result<Option<Span>, jiff::Error> {
    for &unit in units {
        // Weeks are only kept when they are also the largest unit.
        let biggest = if unit == Unit::Week { Unit::Week } else { Unit::Year };
        let rounded = span.round(
            SpanRound::new()
                .largest(biggest)
                .smallest(unit)
                .mode(RoundMode::Trunc)
                .relative(from),
        )?;
        if !rounded.is_zero() {
            return Ok(Some(rounded));
        }
    }
    Ok(None)
}

/// Writes a span of one unit as `3 minutes ago` or `in 3 minutes`, or
/// `3m ago` or `in 3m` when compact.
fn describe(span: &Span, compact: bool) -> String {
    let printer = if compact {
        SpanPrinter::new()
            .designator(Designator::Compact)
            .spacing(Spacing::None)
    } else {
        SpanPrinter::new()
            .designator(Designator::Verbose)
            .spacing(Spacing::BetweenUnitsAndDesignators)
    };
    let text = printer.direction(Direction::Suffix).span_to_string(span);
    if span.is_negative() { text } else { format!("in {text}") }
}
