//! Tests for this module.

use jiff::tz::{TimeZone, offset};

use super::*;

#[test]
fn test_clock_label_shape() {
    let label = clock_label(1_700_000_000_000).expect("a stamp inside the range");
    assert_eq!(
        label.len(),
        5,
        "an hour and a minute read as HH:MM: {label}"
    );
    let (hour, minute) = label.split_once(':').expect("a colon between them");
    assert_eq!(hour.len(), 2, "the hour is two digits: {label}");
    assert_eq!(minute.len(), 2, "the minute is two digits: {label}");
    assert!(label.chars().all(|c| c.is_ascii_digit() || c == ':'));
}

#[test]
fn test_clock_label_ignores_milliseconds() {
    let whole = clock_label(1_700_000_040_000).expect("a stamp inside the range");
    let within = clock_label(1_700_000_040_499).expect("the same second");
    assert_eq!(
        whole, within,
        "milliseconds inside one second read the same minute"
    );
}

#[test]
fn test_clock_label_rejects_unrepresentable() {
    assert_eq!(
        clock_label(u64::MAX),
        None,
        "a stamp past the range has no label"
    );
    assert_eq!(
        clock_label(i64::MAX as u64),
        None,
        "a stamp that fits the integer but not the date range has no label"
    );
}

#[test]
fn test_clock_label_negative() {
    assert_eq!(
        clock_label_for_millis(-1, TimeZone::UTC).as_deref(),
        Some("23:59"),
        "one millisecond before the epoch reads in the previous minute"
    );
    assert_eq!(
        clock_label_for_millis(i64::MIN, TimeZone::UTC),
        None,
        "a negative value past the date range has no label"
    );
}

#[test]
fn test_clock_label_offsets() {
    assert_eq!(
        clock_label_for_millis(0, TimeZone::UTC).as_deref(),
        Some("00:00")
    );
    assert_eq!(
        clock_label_for_millis(0, TimeZone::fixed(offset(8))).as_deref(),
        Some("08:00")
    );
    assert_eq!(
        clock_label_for_millis(0, TimeZone::fixed(offset(-5))).as_deref(),
        Some("19:00")
    );
}
