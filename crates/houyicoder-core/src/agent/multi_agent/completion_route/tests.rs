//! Unit tests for completion routing transitions.

use super::*;

#[test]
fn test_foreground_starts_undecided() {
    let route = CompletionRoute::new(ChildRunMode::Foreground);
    assert!(!route.notifies_parent());
    assert!(route.route_to_caller(), "the waiting caller receives it");
    assert!(!route.notifies_parent());
}

#[test]
fn test_handover_blocks_caller() {
    let route = CompletionRoute::new(ChildRunMode::Foreground);
    assert!(route.route_to_notification(), "the first handover decides");
    assert!(!route.route_to_caller(), "the caller no longer waits");
    assert!(route.notifies_parent());
}

#[test]
fn test_caller_route_is_idempotent() {
    let route = CompletionRoute::new(ChildRunMode::Foreground);
    assert!(route.route_to_caller());
    assert!(
        route.route_to_caller(),
        "a second report by the same side is not a handover"
    );
}

#[test]
fn test_background_starts_notifying() {
    let route = CompletionRoute::new(ChildRunMode::Background);
    assert!(route.notifies_parent());
    assert!(!route.route_to_caller());
    assert!(
        !route.route_to_notification(),
        "an already backgrounded child has nothing to hand over"
    );
}

#[test]
fn test_second_handover_loses() {
    let route = CompletionRoute::new(ChildRunMode::Foreground);
    assert!(route.route_to_notification());
    assert!(!route.route_to_notification());
}
