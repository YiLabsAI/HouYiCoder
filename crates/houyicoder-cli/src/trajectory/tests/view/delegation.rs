//! Delegation accounting: a resumed child's later return counts only the
//! growth since its prior return, not the full cumulative, at both the
//! session header and the per-turn row.

use super::*;

/// One measured child return carrying the given cumulative totals.
fn return_ev(ts: u64, child: &str, calls: u32, failures: u32) -> SessionLogEntry {
    ev(
        ts,
        SessionEvent::SubagentReturn {
            child_session_id: child.into(),
            status: "completed".into(),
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
