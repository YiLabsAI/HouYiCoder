//! Tests for the per-request output cap. They cover the two-tier working and
//! escalated caps, and the window guard that keeps input plus cap inside the
//! window.

use super::request::request_output_cap;

/// A normal step asks for the working cap even when the model supports far
/// more, so the near-cap detector's threshold stays within reach of a real
/// reply rather than sitting at the model ceiling.
#[test]
fn test_cap_uses_working_default() {
    assert_eq!(
        request_output_cap(384_000, 1_000_000, 10_000, false),
        32_768,
        "a normal step asks for the working cap, not the model ceiling"
    );
}

/// A low-cap model keeps its own lower cap, so the working default is an upper
/// bound rather than a floor that overstates what the model can produce.
#[test]
fn test_cap_respects_low_model() {
    assert_eq!(
        request_output_cap(8_000, 200_000, 5_000, false),
        8_000,
        "a model's own small cap is kept"
    );
}

/// A length retry escalates past the working cap, but not past the model's
/// ceiling.
#[test]
fn test_cap_escalates_on_retry() {
    assert_eq!(
        request_output_cap(384_000, 1_000_000, 20_000, true),
        64_000,
        "a retried step asks for the escalated cap"
    );
    assert_eq!(
        request_output_cap(40_000, 1_000_000, 20_000, true),
        40_000,
        "escalation does not exceed what the model supports"
    );
}

/// The window guard keeps input plus cap inside the window, so an escalated
/// request never exceeds the window on a small-window model and never trips a
/// false overflow.
#[test]
fn test_cap_bounded_by_window() {
    // A 100k window with 90k of input leaves ~8k after the safety margin.
    let cap = request_output_cap(384_000, 100_000, 90_000, true);
    assert!(
        cap < 64_000,
        "the escalated cap is bounded by the room left in the window: {cap}"
    );
    assert_eq!(
        cap,
        100_000 - 90_000 - 2_000,
        "exactly the window room after the input and margin"
    );
}

/// A window smaller than input plus margin still yields a small positive cap,
/// never zero (a zero cap would ask the provider for nothing).
#[test]
fn test_cap_never_zero() {
    assert_eq!(
        request_output_cap(32_768, 1_000, 5_000, false),
        1,
        "a window already past its limit still leaves a positive cap"
    );
}
