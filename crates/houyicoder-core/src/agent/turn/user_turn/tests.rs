//! Tests for this module.

use super::*;

#[test]
fn test_calls_reset_on_begin() {
    let mut turn = UserTurn::default();
    assert_eq!(turn.spend_call(), 1);
    assert_eq!(turn.spend_call(), 2);
    assert_eq!(turn.calls(), 2);
    turn.begin();
    assert_eq!(turn.calls(), 0, "a new turn starts with no calls spent");
}

/// The legs sum, so the leg that finishes a turn reports what the turn
/// spent rather than what that leg alone took.
#[test]
fn test_worked_sums_across_legs() {
    let mut turn = UserTurn::default();
    assert_eq!(turn.take_worked(), None, "no leg ran, so work is unknown");
    turn.account(Duration::from_secs(2));
    turn.account(Duration::from_secs(3));
    assert_eq!(turn.take_worked(), Some(Duration::from_secs(5)));
    assert_eq!(turn.take_worked(), None, "taking the work leaves none");
    turn.account(Duration::from_secs(7));
    turn.begin();
    assert_eq!(turn.take_worked(), None, "a new turn starts unmeasured");
}

/// An approval wait inside a leg comes off the work that leg reports.
#[test]
fn test_wait_comes_off_leg() {
    let mut turn = UserTurn::default();
    turn.deduct_wait(Duration::from_secs(2));
    turn.account(Duration::from_secs(5));
    assert_eq!(turn.take_worked(), Some(Duration::from_secs(3)));
}

/// A wait longer than the leg it belongs to leaves no negative work, and a
/// new turn starts with nothing owed.
#[test]
fn test_wait_clamps_to_leg() {
    let mut turn = UserTurn::default();
    turn.deduct_wait(Duration::from_secs(9));
    turn.account(Duration::from_secs(5));
    assert_eq!(turn.take_worked(), Some(Duration::ZERO));
    turn.begin();
    assert_eq!(turn.pending_wait(), Duration::ZERO);
}

/// Reasoning time sums across the turn's steps and is separate from the work
/// the legs report, because one is think time and the other is the whole turn.
#[test]
fn test_reasoning_sums_across_steps() {
    let mut turn = UserTurn::default();
    assert_eq!(turn.take_reasoning(), None, "no step ran, so none is known");
    turn.add_reasoning(Duration::from_millis(400));
    turn.add_reasoning(Duration::from_millis(600));
    assert_eq!(turn.take_reasoning(), Some(Duration::from_secs(1)));
    assert_eq!(turn.take_reasoning(), None, "taking it leaves none");
    turn.add_reasoning(Duration::from_millis(250));
    turn.begin();
    assert_eq!(turn.take_reasoning(), None, "a new turn starts unmeasured");
}

/// Consecutive identical call steps grow the run and any change resets it, so
/// only a model that repeats one call reaches the breaker limit.
#[test]
fn test_repeat_calls_track() {
    let mut turn = UserTurn::default();
    let call = vec![("bash".to_string(), "{\"command\":\"ls\"}".to_string())];
    assert_eq!(turn.note_calls(call.clone()), 1);
    assert_eq!(turn.note_calls(call.clone()), 2);
    assert_eq!(turn.note_calls(call.clone()), 3);
    let other = vec![("bash".to_string(), "{\"command\":\"pwd\"}".to_string())];
    assert_eq!(turn.note_calls(other), 1, "a different call resets the run");
    assert_eq!(
        turn.note_calls(Vec::new()),
        0,
        "a no-call step clears the run"
    );
    assert_eq!(turn.note_calls(call), 1, "the run restarts after a clear");
}
