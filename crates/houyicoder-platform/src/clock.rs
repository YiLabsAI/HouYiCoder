//! Wall-clock labels for timestamps a session log recorded.
//!
//! A renderer that shows "done at HH:MM" needs the zone rules in force at
//! that instant, not the offset in force when the log is read, so the lookup
//! stays here where the platform's time source lives. The lookup consults the
//! operating system's time zone rules on Unix and the bundled platform
//! database on Windows, so no upper crate carries an operating-system
//! conditional for it.

use jiff::Timestamp;
use jiff::fmt::strtime;
use jiff::tz::TimeZone;

/// The local hour and minute of an epoch-millisecond reading, as HH:MM.
///
/// None when the value cannot be represented as a date, which for a reading
/// taken from a log means the record is unusable rather than that the
/// renderer should guess.
pub fn clock_label(epoch_ms: u64) -> Option<String> {
    let millis = i64::try_from(epoch_ms).ok()?;
    clock_label_for_millis(millis, TimeZone::system())
}

fn clock_label_for_millis(millis: i64, zone: TimeZone) -> Option<String> {
    let instant = Timestamp::from_millisecond(millis).ok()?;
    let zoned = instant.to_zoned(zone);
    strtime::format("%H:%M", &zoned).ok()
}

#[cfg(test)]
mod tests;
