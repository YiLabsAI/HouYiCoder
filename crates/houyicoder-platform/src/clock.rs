//! Wall-clock labels for timestamps a session log recorded.
//!
//! A renderer that shows "done at HH:MM" needs the zone rules in force at
//! that instant, not the offset in force when the log is read, so the lookup
//! stays here where the platform's time source lives. The clock is read
//! through chrono's local time, which consults the operating system, so no
//! upper crate carries an operating-system conditional for it.

use chrono::{DateTime, Local};

/// The local hour and minute of an epoch-millisecond reading, as HH:MM.
///
/// None when the value cannot be represented as a date, which for a reading
/// taken from a log means the record is unusable rather than that the
/// renderer should guess.
pub fn clock_label(epoch_ms: u64) -> Option<String> {
    let millis = i64::try_from(epoch_ms).ok()?;
    let instant = DateTime::from_timestamp_millis(millis)?;
    Some(instant.with_timezone(&Local).format("%H:%M").to_string())
}

#[cfg(test)]
mod tests;
