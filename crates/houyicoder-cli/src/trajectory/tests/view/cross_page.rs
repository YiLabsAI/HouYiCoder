//! A child resumed across a page boundary: the newer page counts only the
//! growth since the older page's prior leg, so two pages shown together agree
//! with one fold over the whole log.

use super::*;

/// One measured child return carrying cumulative counts and input tokens.
fn subagent_return_ev(
    ts: u64,
    child: &str,
    calls: u32,
    failures: u32,
    input_tokens: u64,
) -> SessionLogEntry {
    ev(
        ts,
        SessionEvent::SubagentReturn {
            child_session_id: child.into(),
            status: "completed".into(),
            summary: String::new(),
            result_ref: child.into(),
            input_tokens,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: input_tokens > 0,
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

/// A child resumed across a page boundary counts only the growth since its
/// prior leg in the newer page. Without the carried ledger the newer page
/// treats the later return as a fresh first leg and its turn shows the full
/// cumulative, double-counting what the older page already reported.
#[test]
fn test_cross_page_resumed_child() {
    let page1 = [
        ev(
            10,
            SessionEvent::UserInput {
                text: "first".into(),
            },
        ),
        ev(
            15,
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
        subagent_return_ev(20, "child", 16, 1, 1000),
    ];
    let page2 = [
        ev(
            30,
            SessionEvent::UserInput {
                text: "second".into(),
            },
        ),
        ev(
            35,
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
        subagent_return_ev(40, "child", 17, 1, 1500),
    ];
    let first = resident_page_from(&page1);
    let second = resident_page_with_baseline(&page2, first.accumulator.child_count_baseline());
    let pages: VecDeque<ResidentPage> = [first, second].into_iter().collect();
    let rows = join_rows(&pages);
    let turns: Vec<_> = rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(turns.len(), 2, "two turns, one per page");
    assert_eq!(
        turns[0].tool_count, 16,
        "the first page counts the first leg's work"
    );
    assert_eq!(
        turns[1].tool_count, 1,
        "the newer page counts only the growth, not the cumulative 17"
    );
    assert_eq!(
        turns[0].tokens_in,
        Some(1000),
        "the first page counts the first leg's token spend"
    );
    assert_eq!(
        turns[1].tokens_in,
        Some(1500),
        "the newer page counts the second leg's own token spend"
    );
}
