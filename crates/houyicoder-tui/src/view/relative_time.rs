//! Shared time formatting: a relative stamp for an epoch-second timestamp, and
//! a span for a duration. Pure functions (now passed in, not read from
//! SystemTime) so tests are deterministic and the display does not drift
//! between redraws. The caller computes now from SystemTime at its call site.
//!
//! The span labels come in two steps on purpose: the turn and event rows print
//! tenths of a second, and a one-line summary row reads at whole seconds.

use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// A measured span as the status pane's latency rows print it: milliseconds
/// below a second, tenths at or above one.
pub(crate) fn span_label(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// The session's wall time as the summary header prints it: the shared span
/// label, and an em dash when the log carried no event to measure between.
pub(crate) fn session_span_label(ms: Option<u64>) -> String {
    match ms {
        None => "—".to_string(),
        Some(ms) => summary_span_label(ms),
    }
}

/// A measured span at the coarse step a one-line summary reads: milliseconds
/// below a second, then the compact label that steps up through the units.
/// Dividing a span under a second to whole seconds would print work that took
/// 620ms as no time at all.
pub(crate) fn summary_span_label(ms: u64) -> String {
    if ms == 0 {
        "<1ms".to_string()
    } else if ms < 1000 {
        format!("{ms}ms")
    } else {
        format_span_secs(ms / 1000)
    }
}

/// A turn's span as the transcript's summary row prints it. Below a second the
/// label is in milliseconds; at or above one it rounds to the nearest whole
/// second, and a rounded span of a minute or more carries into minutes and
/// hours. The rounding happens first so the seconds and the carried form agree
/// about which boundary the span reached. A one-line record reads at a coarser
/// step than the turn rows' tenths, and a span below that step states its
/// milliseconds rather than rounding to a second the turn never took.
pub(crate) fn turn_span_label(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let secs = ms.saturating_add(500) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format_span_secs(secs)
    }
}

/// Format an epoch-second timestamp as a short relative string: "just
/// now", "5m ago", "3h ago", "2d ago", "1w ago". saturating_sub guards
/// against a clock set before the epoch. Returns "never" when epoch is
/// 0 (the never-invoked sentinel).
pub(crate) fn relative_time(now: u64, epoch: u64) -> String {
    if epoch == 0 {
        return "never".to_string();
    }
    let elapsed = now.saturating_sub(epoch);
    if elapsed < 60 {
        "just now".to_string()
    } else if elapsed < 3600 {
        format!("{}m ago", elapsed / 60)
    } else if elapsed < 86400 {
        format!("{}h ago", elapsed / 3600)
    } else if elapsed < 604800 {
        format!("{}d ago", elapsed / 86400)
    } else {
        format!("{}w ago", elapsed / 604800)
    }
}

/// A span of time as a compact display string: milliseconds below a second,
/// tenths of a second below a minute, then whole minutes, hours, and days with
/// the next unit down. A turn that ran for hours reads as a duration rather
/// than as a six-figure second count.
pub(crate) fn format_span_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format_span_secs(ms / 1000)
    }
}

/// A span already counted in whole seconds, for a session total: seconds below
/// a minute, then whole minutes, hours, and days, each carrying the next unit
/// down. Days keep only hours, because a session read at the day scale does
/// not need its minutes.
pub(crate) fn format_span_secs(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = secs / 3600 % 24;
    let mins = secs / 60 % 60;
    let rem = secs % 60;
    match (days, hours, mins) {
        (0, 0, 0) => format!("{rem}s"),
        (0, 0, m) if rem == 0 => format!("{m}m"),
        (0, 0, m) => format!("{m}m {rem}s"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

/// Read the current epoch seconds from SystemTime. Centralized so both
/// callers (worktree_pane, skills_pane) share the same clock-read path.
pub(crate) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
