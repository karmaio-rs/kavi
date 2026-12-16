//! Conversions between the public `jiff` durations and the runtime's timers.

use std::time::Duration;

use jiff::SignedDuration;

/// Converts a public duration for the runtime's timers, treating a negative
/// duration as zero.
#[inline]
pub(crate) fn to_std(duration: SignedDuration) -> Duration {
    Duration::try_from(duration).unwrap_or(Duration::ZERO)
}
