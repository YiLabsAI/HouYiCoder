//! Delegation accounting: a resumed child's later return counts only the
//! growth since its prior return, not the full cumulative, at both the
//! session header and the per-turn row.

use super::super::paging::{disk_reader_at, pump};
use super::*;
use futures::executor::block_on;
use std::fs::remove_dir_all;

/// One measured child return carrying the given cumulative totals.
fn return_ev(ts: u64, child: &str, calls: u32, failures: u32) -> SessionLogEntry {
    return_with(ts, child, "completed", calls, failures)
}

/// One measured child return with a given status.
fn return_with(ts: u64, child: &str, status: &str, calls: u32, failures: u32) -> SessionLogEntry {
    ev(
        ts,
        SessionEvent::SubagentReturn {
            child_session_id: child.into(),
            status: status.into(),
            summary: String::new(),
            result_ref: child.into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: false,
            cache_read_reported: false,
            cache_write_reported: false,
            tool_calls: calls,
            tool_failures: failures,
            duration_ms: 0,
            ledger_measured: true,
            orphaned: false,
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
        },
    )
}

/// The session header a resumed child produces counts only the growth between
/// its returns, not each cumulative. A child that ran 16 calls with 1 failure
/// and then 1 more call folds to 17 calls and 1 failure, not 33 and 2.
#[test]
fn test_resumed_child_counted_once() {
    let events = vec![return_ev(10, "child", 16, 1), return_ev(20, "child", 17, 1)];
    let view = build_view(&events, "test", 0);
    assert_eq!(
        view.tool_calls, 17,
        "the header counts the growth, not the second cumulative"
    );
    assert_eq!(view.failures, 1);
}

/// A child resumed across two turns counts only the work each turn's leg did,
/// not the cumulative the return carries. Turn 1 shows 16 calls; turn 2 shows
/// 1, the growth since the first leg, not 17.
#[test]
fn test_per_turn_child_delta() {
    let events = vec![
        ev(
            10,
            SessionEvent::UserInput {
                text: "first".into(),
            },
        ),
        ev(
            20,
            SessionEvent::SubagentSpawn {
                child_session_id: "child".into(),
                subagent_type: "worker".into(),
                prompt_summary: "go".into(),
                isolation: String::new(),
                policy: String::new(),
                trigger_source: String::new(),
                run_in_background: false,
            },
        ),
        return_ev(30, "child", 16, 1),
        ev(
            40,
            SessionEvent::UserInput {
                text: "second".into(),
            },
        ),
        ev(
            50,
            SessionEvent::SubagentSpawn {
                child_session_id: "child".into(),
                subagent_type: "worker".into(),
                prompt_summary: "again".into(),
                isolation: String::new(),
                policy: String::new(),
                trigger_source: String::new(),
                run_in_background: false,
            },
        ),
        return_ev(60, "child", 17, 1),
    ];
    let view = build_view(&events, "test", 0);
    let turns: Vec<_> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(turns.len(), 2, "two turns");
    assert_eq!(
        turns[0].tool_count, 16,
        "the first turn counts the first leg's full work"
    );
    assert_eq!(
        turns[1].tool_count, 1,
        "the second turn counts only the growth, not the cumulative 17"
    );
}

/// The session header, the turn row, and the turn's detail state one count of
/// calls and one count of failures. The delegation's own call counts once, its
/// failed run counts once on top of the child's failures, its launch result is
/// not counted again, and a call a hook refused is stopped rather than failed.
#[test]
fn test_counts_agree_across_levels() {
    let call = |ts, id: &str, tool: &str| {
        ev(
            ts,
            SessionEvent::ToolCall {
                call_id: id.into(),
                tool: tool.into(),
                input: serde_json::json!({"command": "cargo test"}),
            },
        )
    };
    let result = |ts, id: &str, output: serde_json::Value| {
        ev(
            ts,
            SessionEvent::ToolResult {
                call_id: id.into(),
                output,
                duration_ms: 5,
            },
        )
    };
    let events = vec![
        ev(10, SessionEvent::UserInput { text: "go".into() }),
        call(20, "c1", "bash"),
        result(
            30,
            "c1",
            serde_json::json!({"error": "exit 1", "exit_code": 1}),
        ),
        call(40, "c2", "bash"),
        result(
            50,
            "c2",
            serde_json::json!({"error": "blocked by hook", "not_run": true,
                "refused": {"by": "hook", "verdict": "deny"}}),
        ),
        call(60, "c3", "agent"),
        ev(
            70,
            SessionEvent::SubagentSpawn {
                child_session_id: "child".into(),
                subagent_type: "worker".into(),
                prompt_summary: "go".into(),
                isolation: String::new(),
                policy: String::new(),
                trigger_source: "model:c3".into(),
                run_in_background: true,
            },
        ),
        result(80, "c3", serde_json::json!({"error": "launch report"})),
        return_with(90, "child", "timed_out", 5, 2),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t.clone(),
        _ => panic!("the first row is a turn"),
    };
    assert_eq!(
        turn.tool_count,
        3 + 5,
        "three calls of the turn and five of the child"
    );
    assert_eq!(
        turn.tool_fail,
        1 + 2 + 1,
        "a failed call, two child failures, a failed run"
    );
    assert_eq!(
        view.tool_calls, turn.tool_count,
        "the header is the sum of the rows"
    );
    assert_eq!(
        view.failures, turn.tool_fail,
        "the header is the sum of the rows"
    );
    let records = records_of(&events, 1);
    let failures: usize = records.iter().map(|r| r.failures).sum();
    assert_eq!(failures, turn.tool_fail, "the detail sums to the row");
    let stopped: Vec<_> = records
        .iter()
        .filter(|r| r.outcome == RecordOutcome::Stopped)
        .collect();
    assert_eq!(stopped.len(), 1, "the refused call is stopped");
    assert_eq!(stopped[0].failures, 0, "and is not a failure");

    // The paged header reads the session summary rather than the resident
    // fold, and states the same two figures.
    let (store, reader, sid, _history, root) = disk_reader_at(0);
    for event in &events {
        let mut entry = event.clone();
        entry.session = sid;
        block_on(store.append(entry)).expect("append");
    }
    let paged = pump(&reader);
    assert_eq!(
        paged.tool_calls, turn.tool_count,
        "the summary counts calls alike"
    );
    assert_eq!(
        paged.failures, turn.tool_fail,
        "the summary counts failures alike"
    );
    drop(remove_dir_all(root));
}
