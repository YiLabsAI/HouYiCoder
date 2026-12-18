//! Tests for tool execution anchors and approval waits: where a tool bar
//! starts on the timeline and how long the user was asked before it ran.

use super::super::view::*;
use super::test_support::ev;
use houyicoder_context::{PermissionVerdict, SessionEvent, SessionLogEntry};
use houyicoder_tui::view::trajectory_pane::{
    TrajectoryRecord, TrajectoryRecordKind, TrajectoryRow,
};

/// One tool record from a small history.
fn only_tool(events: &[SessionLogEntry]) -> TrajectoryRecord {
    let view = build_view(events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    records_of(events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Tool)
        .expect("the call is a record")
}

/// A call asked at 39.1s and approved at 156.1s ran for 99ms before its result
/// landed at 161.3s. The bar must start at the recorded execution start, never
/// at the earlier ToolCall that sits before the approval wait.
#[test]
fn test_approval_wait_anchors_bar() {
    let events = vec![
        ev(0, SessionEvent::UserInput { text: "run".into() }),
        ev(
            38_700,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "python3 tool.py"}),
            },
        ),
        ev(
            39_100,
            SessionEvent::PermissionAsked {
                call_id: "c1".into(),
                tool: "bash".into(),
                tier: None,
            },
        ),
        ev(
            156_100,
            SessionEvent::PermissionDecision {
                call_id: "c1".into(),
                tool: "bash".into(),
                verdict: PermissionVerdict::Approved,
                scope: "once".into(),
                validator: None,
                reason: None,
                tier: None,
                resolution: None,
            },
        ),
        ev(
            161_300,
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                output: serde_json::json!({"stdout": "ok"}),
                duration_ms: 99,
                started_at_ms: Some(161_200),
                diff: None,
            },
        ),
    ];
    let tool = only_tool(&events);
    assert_eq!(tool.start_ms, 161_200);
    assert!(
        tool.start_ms >= 156_000,
        "the bar never starts before approval"
    );
    assert!(
        tool.summary.contains("approval 1m 57s"),
        "the wait is stated on the row: {}",
        tool.summary
    );
}

/// Two tools in one parallel batch start at different wall-clock times; each
/// bar anchors on its own recorded start rather than on the shared call time.
#[test]
fn test_parallel_batch_start_times() {
    let events = vec![
        ev(0, SessionEvent::UserInput { text: "run".into() }),
        ev(
            2_000,
            SessionEvent::ToolCall {
                call_id: "a".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "sleep 1"}),
            },
        ),
        ev(
            2_000,
            SessionEvent::ToolCall {
                call_id: "b".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "sleep 2"}),
            },
        ),
        ev(
            9_000,
            SessionEvent::ToolResult {
                call_id: "b".into(),
                output: serde_json::json!({"stdout": "b"}),
                duration_ms: 2_000,
                started_at_ms: Some(7_000),
                diff: None,
            },
        ),
        ev(
            11_000,
            SessionEvent::ToolResult {
                call_id: "a".into(),
                output: serde_json::json!({"stdout": "a"}),
                duration_ms: 1_000,
                started_at_ms: Some(10_000),
                diff: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let records = records_of(&events, turn.n);
    let a = records
        .iter()
        .find(|r| r.summary.contains("sleep 1"))
        .expect("call a");
    let b = records
        .iter()
        .find(|r| r.summary.contains("sleep 2"))
        .expect("call b");
    assert_eq!(a.start_ms, 10_000);
    assert_eq!(b.start_ms, 7_000);
    assert!(!a.summary.contains("approval"));
}

/// A log written before the start time was recorded falls back to the result
/// timestamp less the measured duration, floored at the call timestamp.
#[test]
fn test_legacy_result_start_fallback() {
    let events = vec![
        ev(0, SessionEvent::UserInput { text: "run".into() }),
        ev(
            10_000,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "slow"}),
            },
        ),
        ev(
            20_000,
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                output: serde_json::json!({"stdout": "ok"}),
                duration_ms: 5_000,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    let tool = only_tool(&events);
    assert_eq!(tool.start_ms, 15_000);
}

/// A duration longer than the gap since the call never pulls the bar before
/// the call itself.
#[test]
fn test_legacy_long_result_floor() {
    let events = vec![
        ev(0, SessionEvent::UserInput { text: "run".into() }),
        ev(
            10_000,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "slow"}),
            },
        ),
        ev(
            20_000,
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                output: serde_json::json!({"stdout": "ok"}),
                duration_ms: 15_000,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    let tool = only_tool(&events);
    assert_eq!(tool.start_ms, 10_000);
}

/// A sub-100ms approval wait stays out of the summary, so fast automatic
/// approvals do not clutter the row.
#[test]
fn test_approval_note_short_wait() {
    let tool = approval_note_case(40);
    assert!(!tool.summary.contains("approval"), "{}", tool.summary);
}

/// The 100ms boundary: 99ms stays out of the summary and 100ms is stated.
#[test]
fn test_approval_note_boundary() {
    let under = approval_note_case(99);
    assert!(!under.summary.contains("approval"), "{}", under.summary);
    let at = approval_note_case(100);
    assert!(
        at.summary.contains("approval 100ms"),
        "the boundary wait is stated: {}",
        at.summary
    );
}

/// Build the single-call case whose permission wait lasts the given
/// milliseconds.
fn approval_note_case(wait_ms: u64) -> TrajectoryRecord {
    let asked = 100;
    let decided = asked + wait_ms;
    let events = vec![
        ev(0, SessionEvent::UserInput { text: "run".into() }),
        ev(
            10,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "fast"}),
            },
        ),
        ev(
            asked,
            SessionEvent::PermissionAsked {
                call_id: "c1".into(),
                tool: "bash".into(),
                tier: None,
            },
        ),
        ev(
            decided,
            SessionEvent::PermissionDecision {
                call_id: "c1".into(),
                tool: "bash".into(),
                verdict: PermissionVerdict::Approved,
                scope: "once".into(),
                validator: None,
                reason: None,
                tier: None,
                resolution: None,
            },
        ),
        ev(
            decided + 10,
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                output: serde_json::json!({"stdout": "ok"}),
                duration_ms: 5,
                started_at_ms: Some(decided),
                diff: None,
            },
        ),
    ];
    only_tool(&events)
}

/// A call whose measured duration rounds to zero still anchors on its recorded
/// start, so an approved quick tool never draws before its approval.
#[test]
fn test_zero_duration_start_anchor() {
    let events = vec![
        ev(0, SessionEvent::UserInput { text: "run".into() }),
        ev(
            1_000,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "instant"}),
            },
        ),
        ev(
            2_000,
            SessionEvent::PermissionAsked {
                call_id: "c1".into(),
                tool: "bash".into(),
                tier: None,
            },
        ),
        ev(
            9_000,
            SessionEvent::PermissionDecision {
                call_id: "c1".into(),
                tool: "bash".into(),
                verdict: PermissionVerdict::Approved,
                scope: "once".into(),
                validator: None,
                reason: None,
                tier: None,
                resolution: None,
            },
        ),
        ev(
            9_000,
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                output: serde_json::json!({"stdout": "ok"}),
                duration_ms: 0,
                started_at_ms: Some(9_000),
                diff: None,
            },
        ),
    ];
    let tool = only_tool(&events);
    assert_eq!(tool.start_ms, 9_000);
}
