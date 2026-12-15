//! A window that reaches the history's first byte numbers the same turns the
//! head counts, so it reports nothing hidden before its first row.

use super::*;
use std::fs::remove_dir_all;

/// A log that opens mid-run carries a stretch before its first prompt that
/// the head counts as a turn. The tail page that reaches the log's start keeps
/// that stretch as a turn too, as the head page does, rather than dropping it
/// as the fragment of a turn behind the page: no turn is behind it.
#[test]
fn test_window_start_counts_lead() {
    let (store, reader, sid, _history, root) = disk_reader_at(0);
    let rt = Runtime::new().expect("test runtime");
    let events = [
        SessionEvent::TurnStarted {
            turn: 1,
            call_in_turn: 0,
        },
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "read".into(),
            input: serde_json::json!({"path": "a.rs"}),
        },
        SessionEvent::tool_result("c1", serde_json::json!({"output": "ok"})),
        SessionEvent::UserInput { text: "one".into() },
        SessionEvent::UserInput { text: "two".into() },
    ];
    for (ts, event) in events.into_iter().enumerate() {
        rt.block_on(store.append(SessionLogEntry {
            id: EventId::new(),
            session: sid,
            ts: ts as u64,
            prev_hash: None,
            event,
        }))
        .expect("append");
    }
    let view = pump(&reader);
    let numbers: Vec<usize> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn.n),
            _ => None,
        })
        .collect();
    assert_eq!(view.total_turns, 3, "the head counts the leading stretch");
    assert_eq!(
        numbers,
        vec![1, 2, 3],
        "and the window holds it as turn one"
    );
    assert_eq!(view.hidden_turns, 0);
    drop(remove_dir_all(root));
}
