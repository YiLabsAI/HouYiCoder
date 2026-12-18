//! Tests for the page accumulator's history release.

use super::FoldMode;
use super::PageAccumulator;
use crate::trajectory::tests::test_support::ev;
use houyicoder_context::{SessionEvent, SessionLogEntry};

/// A log with one turn that carries a delegation call, a spawn, a tool call,
/// and results, so the fold has call and record history to release.
fn tool_turn_events() -> Vec<SessionLogEntry> {
    vec![
        ev(
            1000,
            SessionEvent::UserInput {
                text: "prompt".into(),
            },
        ),
        ev(
            1050,
            SessionEvent::ToolCall {
                call_id: "d1".into(),
                tool: "agent".into(),
                input: serde_json::json!({"prompt": "go"}),
            },
        ),
        ev(1060, spawn_event("go")),
        ev(
            1100,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "echo hi"}),
            },
        ),
        ev(
            1200,
            SessionEvent::ToolResult {
                call_id: "c1".into(),
                output: serde_json::json!({"stdout": "hi"}),
                duration_ms: 5,
                started_at_ms: None,
                diff: None,
            },
        ),
    ]
}

/// A subagent spawn, the same shape the paging tests use.
fn spawn_event(summary: &str) -> SessionEvent {
    SessionEvent::SubagentSpawn {
        child_session_id: "child".into(),
        subagent_type: "worker".into(),
        prompt_summary: summary.to_string(),
        isolation: String::new(),
        policy: String::new(),
        trigger_source: String::new(),
        run_in_background: false,
    }
}

/// Releasing a page's history drops the indexed payloads with their capacity:
/// a swap that left the collections holding their own contents again would
/// keep every cached page at the memory cost of its full event bodies.
#[test]
fn test_release_history_drops_buffers() {
    let events = tool_turn_events();
    let mut acc = PageAccumulator::from_events(&events, 1, FoldMode::Summary);
    // Close the open turn the way a completed page does, so its records land
    // in the accumulator the release will drop.
    drop(acc.finish());
    assert!(!acc.calls.is_empty(), "the fold indexed a tool call");
    assert!(!acc.spawned.is_empty(), "the fold tracked the spawn");
    assert!(!acc.records.is_empty(), "the fold kept the turn's records");
    acc.release_history();
    assert!(acc.calls.is_empty(), "the call index is dropped");
    assert!(
        acc.calls.capacity() == 0,
        "the call index released its capacity"
    );
    assert!(acc.spawned.is_empty(), "the spawn set is dropped");
    assert!(
        acc.spawned.capacity() == 0,
        "the spawn set released its capacity"
    );
    assert!(acc.unclaimed.is_empty(), "the unclaimed list is dropped");
    assert!(
        acc.unclaimed.capacity() == 0,
        "the unclaimed list released its capacity"
    );
    assert!(acc.records.is_empty(), "the records are dropped");
    assert!(
        acc.records.capacity() == 0,
        "the records released their capacity"
    );
    // The folded rows themselves survive: the rows a cached page serves are
    // the reason it was kept.
    assert_eq!(acc.rows().len(), 1, "the folded turn stays");
}
