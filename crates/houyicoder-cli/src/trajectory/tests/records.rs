//! Tests for per-record assembly: tool merging, delegations, context and
//! memory rows, hook verdicts, and call numbering.

use super::super::view::*;
use houyicoder_context::HookVerdictKind;
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_tui::view::trajectory_pane::{RecordOutcome, TrajectoryRecordKind, TrajectoryRow};

fn ev(ts: u64, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts,
        prev_hash: None,
        event: kind,
    }
}

/// A tool call whose result never lands is pending, not a success: the pane
/// must not put a checkmark on work that may still fail.
#[test]
fn test_tool_without_result_pending() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "sleep 999"}),
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let tool = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Tool)
        .expect("the call is a record");
    assert_eq!(tool.outcome, RecordOutcome::Pending);
    assert_eq!(tool.duration_ms, 0, "no result means no duration");
    assert!(tool.output.is_none());
    assert_eq!(turn.tool_count, 1);
    assert_eq!(turn.tool_fail, 0, "pending is not a failure either");
}

/// A delegation merges its spawn and return into one Agent record spanning the
/// child's life, so the parent turn shows the work it delegated rather than two
/// unrelated log lines.
#[test]
fn test_agent_merges_spawn_return() {
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "explore".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::SubagentSpawn {
                child_session_id: "child-1".into(),
                subagent_type: "explore".into(),
                prompt_summary: "find the auth code".into(),
                isolation: "worktree".into(),
                policy: "read-only".into(),
                trigger_source: "model:c1".into(),
                run_in_background: false,
            },
        ),
        ev(
            900,
            SessionEvent::SubagentReturn {
                child_session_id: "child-1".into(),
                status: "completed".into(),
                summary: "auth lives in src/auth.rs".into(),
                result_ref: "child-1".into(),
                input_tokens: 18000,
                output_tokens: 400,
                cache_read_input_tokens: 17000,
                cache_write_input_tokens: 0,
                reasoning_tokens: 100,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: true,
                tool_calls: 0,
                tool_failures: 0,
                duration_ms: 0,
                ledger_measured: true,
                orphaned: false,
                cut_axis: None,
                soft_wrapped: None,
                wrap_rescued: None,
                effective_tokens: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let agents: Vec<_> = records_of(&events, turn.n)
        .into_iter()
        .filter(|r| r.kind == TrajectoryRecordKind::Agent)
        .collect();
    assert_eq!(agents.len(), 1, "spawn and return are one record");
    assert_eq!(agents[0].name.as_deref(), Some("explore"));
    assert_eq!(agents[0].duration_ms, 790, "spans spawn to return");
    assert_eq!(agents[0].outcome, RecordOutcome::Ok);
    let usage = agents[0]
        .usage
        .expect("child usage is attached to the record for L2 display");
    assert_eq!(usage.input, Some(18000));
    assert_eq!(usage.output, Some(400));
    assert_eq!(usage.cache_read, Some(17000));
    assert_eq!(
        turn.tokens_in,
        Some(18000),
        "turn row tokens fold the child usage too"
    );
    assert_eq!(turn.tokens_out, Some(400));
    assert_eq!(turn.cache_read, Some(17000));
    assert!(
        agents[0]
            .output
            .as_deref()
            .unwrap_or("")
            .contains("src/auth.rs"),
        "the child's result rides the same record"
    );
}

/// A queued user message delivered mid-turn is context inside the running turn,
/// not a new turn: the user did not start a new request.
#[test]
fn test_mid_turn_input_context() {
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "start".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            120,
            SessionEvent::MidTurnInput {
                text: "also check the tests".into(),
                pending_input_id: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    assert_eq!(view.total_turns, 1, "an interjection is not a new turn");
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let contexts: Vec<_> = records_of(&events, turn.n)
        .into_iter()
        .filter(|r| r.kind == TrajectoryRecordKind::Context)
        .collect();
    assert_eq!(contexts.len(), 2, "the prompt and the update");
    assert_eq!(
        contexts[1].name.as_deref(),
        Some("User update"),
        "the update is labelled on the context lane"
    );
    assert!(
        contexts[1].summary.contains("User update:"),
        "the summary names the interjection: {}",
        contexts[1].summary
    );
    assert!(
        contexts[1]
            .input
            .as_deref()
            .unwrap_or("")
            .contains("also check the tests")
    );
}

/// A memory recall is its own record carrying the recalled keys, so the turn
/// shows what the model was handed rather than hiding it in the prompt.
#[test]
fn test_memory_recall_is_record() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            150,
            SessionEvent::MemoryRecall {
                text: "<system-reminder>remembered fact</system-reminder>".into(),
                keys: vec!["commit-flow".into(), "gate-decide".into()],
                bytes: 2048,
                duration_ms: Some(12),
                origin: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let memory = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Memory)
        .expect("the recall is a record");
    assert!(
        memory
            .summary
            .contains("recalled 2 memories (2.0KB) · commit-flow, gate-decide"),
        "the row names the recall and counts its items: {}",
        memory.summary
    );
    assert_eq!(
        memory.input.as_deref(),
        Some("commit-flow\ngate-decide"),
        "the drill-down lists the recalled keys and no repeated size"
    );
    assert_eq!(
        memory.output.as_deref(),
        Some("remembered fact"),
        "the content is the recall text without its reminder wrapper"
    );
    assert_eq!(
        memory.duration_ms, 12,
        "the measured recall time is the row's duration"
    );
    assert!(memory.duration_measured, "the recall was timed");
    assert_eq!(
        memory.start_ms, 38,
        "the bar starts before the event timestamp by the measured time"
    );
}

fn turn_usage(ts: u64, input: u64, cache_read: u64) -> SessionLogEntry {
    ev(
        ts,
        SessionEvent::TurnUsage {
            turn: 1,
            call_in_turn: 1,
            input_tokens: input,
            output_tokens: 10,
            cache_read_input_tokens: cache_read,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            model: "m".into(),
            recovery: false,
            effort: None,
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: false,
            cas_recorded: false,
            compaction: false,
        },
    )
}

/// A cache break names its cause, uncached tokens, and effect from the
/// durable fields the detector recorded.
#[test]
fn test_cache_break_records_metrics() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        turn_usage(110, 1_000, 900),
        ev(
            115,
            SessionEvent::CacheBreak {
                cause: "ttl-expired".into(),
                prev_input_tokens: Some(1_000),
                input_tokens: Some(1_200),
                cache_read_tokens: Some(100),
                shortfall_tokens: Some(500),
                idle_ms: Some(300_000),
                folded_payloads: Some(2),
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let cache = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Cache)
        .expect("the cache break is a record");
    assert_eq!(cache.name.as_deref(), Some("ttl expired"));
    assert!(
        cache
            .summary
            .contains("cache miss · ttl expired · 1100 uncached · 5m idle"),
        "{}",
        cache.summary
    );
    let tokens = cache.input.as_deref().unwrap_or("");
    for part in [
        "1200 input",
        "100 cached (8.3%)",
        "1100 uncached",
        "500 shortfall",
        "2 payloads folded",
    ] {
        assert!(tokens.contains(part), "missing {part} in {tokens}");
    }
    assert!(
        cache
            .output
            .as_deref()
            .unwrap_or("")
            .contains("provider cache expired"),
        "{:?}",
        cache.output
    );
    assert!(!cache.duration_measured, "a cache row has no span");
}

/// An old cache break without metric fields derives the uncached tokens from
/// the neighbouring usage rows and still states the cause and effect.
#[test]
fn test_cache_break_legacy_fallback() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        turn_usage(110, 1_000, 900),
        turn_usage(120, 1_200, 100),
        ev(
            125,
            SessionEvent::CacheBreak {
                cause: "compact".into(),
                prev_input_tokens: None,
                input_tokens: None,
                cache_read_tokens: None,
                shortfall_tokens: None,
                idle_ms: None,
                folded_payloads: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let cache = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Cache)
        .expect("the cache break is a record");
    assert!(
        cache
            .summary
            .contains("cache miss · compaction · 1100 uncached"),
        "{}",
        cache.summary
    );
    let tokens = cache.input.as_deref().unwrap_or("");
    assert!(
        tokens.contains("1200 input · 100 cached (8.3%) · 1100 uncached"),
        "{tokens}"
    );
    assert!(
        cache
            .output
            .as_deref()
            .unwrap_or("")
            .contains("compaction rewrote the prefix"),
        "{:?}",
        cache.output
    );
}

/// A legacy cache break beside a call whose cache read was never reported
/// omits the cached and uncached figures instead of inventing a zero read.
#[test]
fn test_cache_break_partial_provenance() {
    let mut partial = turn_usage(110, 5_000, 900);
    if let SessionEvent::TurnUsage {
        input_reported,
        cache_read_reported,
        ..
    } = &mut partial.event
    {
        *input_reported = true;
        *cache_read_reported = false;
    }
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        turn_usage(108, 1_000, 900),
        partial,
        ev(
            115,
            SessionEvent::CacheBreak {
                cause: "compact".into(),
                prev_input_tokens: None,
                input_tokens: None,
                cache_read_tokens: None,
                shortfall_tokens: None,
                idle_ms: None,
                folded_payloads: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let cache = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Cache)
        .expect("the cache break is a record");
    assert!(
        !cache.summary.contains("uncached"),
        "unknown cache read is not zero: {}",
        cache.summary
    );
    let tokens = cache.input.as_deref().unwrap_or("");
    assert!(tokens.contains("5000 input"), "{tokens}");
    assert!(
        !tokens.contains("cached") && !tokens.contains("uncached"),
        "{tokens}"
    );
}

/// A recall timed at zero is measured and reads under a millisecond; one whose
/// log carried no timing stays unmeasured.
#[test]
fn test_memory_recall_timing_measured() {
    let base = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
    ];
    let with_recall = |event: SessionEvent| {
        let mut events = base.clone();
        events.push(ev(150, event));
        let view = build_view(&events, "test", 0);
        let turn = match &view.rows[0] {
            TrajectoryRow::Turn(t) => t,
            _ => unreachable!(),
        };
        records_of(&events, turn.n)
            .into_iter()
            .find(|r| r.kind == TrajectoryRecordKind::Memory)
            .expect("a memory record")
    };
    let measured = with_recall(SessionEvent::MemoryRecall {
        text: "fact".into(),
        keys: vec!["k".into()],
        bytes: 4,
        duration_ms: Some(0),
        origin: None,
    });
    assert!(measured.duration_measured);
    assert_eq!(measured.duration_ms, 0);
    let legacy = with_recall(
        serde_json::from_value(serde_json::json!({
            "type": "MemoryRecall",
            "text": "fact"
        }))
        .expect("an old recall event"),
    );
    assert!(!legacy.duration_measured);
}

/// A tool that finishes inside the clock tick still has a measured span, so
/// its row reads as under a millisecond rather than blank. A call that never
/// ran stays unmeasured even when its timestamps were recorded.
#[test]
fn test_fast_tool_measured() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "m1".into(),
                tool: "memory_read".into(),
                input: serde_json::json!({"key": "fact"}),
            },
        ),
        ev(
            115,
            SessionEvent::ToolResult {
                call_id: "m1".into(),
                output: serde_json::json!({"content": "remembered"}),
                duration_ms: 0,
                started_at_ms: Some(115),
                diff: None,
            },
        ),
        ev(
            120,
            SessionEvent::ToolCall {
                call_id: "m2".into(),
                tool: "read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
        ),
        ev(
            125,
            SessionEvent::ToolResult {
                call_id: "m2".into(),
                output: serde_json::json!({"not_run": true}),
                duration_ms: 0,
                started_at_ms: Some(125),
                diff: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let tools = records_of(&events, turn.n);
    let fast = tools
        .iter()
        .find(|r| r.name.as_deref() == Some("memory_read"))
        .expect("the memory row");
    assert!(
        fast.duration_measured,
        "a zero millisecond span was measured"
    );
    assert_eq!(fast.duration_ms, 0);
    let stopped = tools
        .iter()
        .find(|r| r.name.as_deref() == Some("read"))
        .expect("the read row");
    assert_eq!(stopped.outcome, RecordOutcome::Stopped);
    assert!(
        !stopped.duration_measured,
        "a call that never ran has no span"
    );
}

/// A hook block or a user refusal never ran, so a recorded timestamp must not
/// turn it into a measured span.
#[test]
fn test_never_ran_unmeasured() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "m3".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            },
        ),
        ev(
            115,
            SessionEvent::ToolResult {
                call_id: "m3".into(),
                output: serde_json::json!({"refused": {"by": "hook", "verdict": "deny"}}),
                duration_ms: 0,
                started_at_ms: Some(115),
                diff: None,
            },
        ),
        ev(
            120,
            SessionEvent::ToolCall {
                call_id: "m4".into(),
                tool: "edit".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
        ),
        ev(
            125,
            SessionEvent::ToolResult {
                call_id: "m4".into(),
                output: serde_json::json!({"refused": {"by": "user", "verdict": "reject"}}),
                duration_ms: 0,
                started_at_ms: Some(125),
                diff: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let tools = records_of(&events, turn.n);
    let blocked = tools
        .iter()
        .find(|r| r.name.as_deref() == Some("bash"))
        .expect("the blocked row");
    assert_eq!(blocked.outcome, RecordOutcome::Blocked);
    assert!(!blocked.duration_measured, "a hook block has no span");
    let refused = tools
        .iter()
        .find(|r| r.name.as_deref() == Some("edit"))
        .expect("the refused row");
    assert_eq!(refused.outcome, RecordOutcome::Refused);
    assert!(!refused.duration_measured, "a refusal has no span");
}

/// A model delegation is issued as a tool call. The turn shows one Agent record
/// for the delegation, so the tool call it was spawned from must not also
/// appear: that would count the same work twice, once as the mechanism and once
/// as the delegation.
#[test]
fn test_delegation_hides_tool_call() {
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "explore".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            108,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "agent".into(),
                input: serde_json::json!({"type": "explore"}),
            },
        ),
        ev(
            110,
            SessionEvent::SubagentSpawn {
                child_session_id: "child-1".into(),
                subagent_type: "explore".into(),
                prompt_summary: "find the auth code".into(),
                isolation: "worktree".into(),
                policy: "read-only".into(),
                trigger_source: "model:c1".into(),
                run_in_background: false,
            },
        ),
        ev(
            900,
            SessionEvent::SubagentReturn {
                child_session_id: "child-1".into(),
                status: "completed".into(),
                summary: "done".into(),
                result_ref: "child-1".into(),
                input_tokens: 100,
                output_tokens: 10,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: true,
                tool_calls: 0,
                tool_failures: 0,
                duration_ms: 0,
                ledger_measured: true,
                orphaned: false,
                cut_axis: None,
                soft_wrapped: None,
                wrap_rescued: None,
                effective_tokens: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    assert_eq!(
        records_of(&events, turn.n)
            .iter()
            .filter(|r| r.kind == TrajectoryRecordKind::Tool)
            .count(),
        0,
        "the delegation's tool call is not a separate record"
    );
    assert_eq!(
        records_of(&events, turn.n)
            .iter()
            .filter(|r| r.kind == TrajectoryRecordKind::Agent)
            .count(),
        1,
        "the delegation itself is"
    );
    assert_eq!(
        turn.tool_count, 1,
        "it is counted once, through the agent record, as the header counts it"
    );
}

/// A tool call the model made directly (not a delegation) still shows as a Tool
/// record, so the delegation rule does not swallow ordinary tool work.
#[test]
fn test_direct_tool_call_shows() {
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "read it".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "c9".into(),
                tool: "read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
        ),
        ev(
            120,
            SessionEvent::ToolResult {
                call_id: "c9".into(),
                output: serde_json::json!({"content": "fn main() {}"}),
                duration_ms: 12,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let tools: Vec<_> = records_of(&events, turn.n)
        .into_iter()
        .filter(|r| r.kind == TrajectoryRecordKind::Tool)
        .collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name.as_deref(), Some("read"));
    assert_eq!(tools[0].outcome, RecordOutcome::Ok);
    assert_eq!(
        tools[0].summary, "a.rs · 1 line, 12B",
        "the row names the target and what the result reported"
    );
}

/// A failed command states its exit and first error line; the row keeps the
/// command on the left so the reader knows which call failed.
#[test]
fn test_bash_row_states_failure() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "run".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "b1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "cargo test"}),
            },
        ),
        ev(
            120,
            SessionEvent::ToolResult {
                call_id: "b1".into(),
                output: serde_json::json!({"success": false, "exit_code": 101, "stderr": "assertion failed\nmore"}),
                duration_ms: 40,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let tool = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Tool)
        .expect("the call is a record");
    assert_eq!(tool.outcome, RecordOutcome::Failed);
    assert_eq!(tool.summary, "$ cargo test → exit 101: assertion failed");
}

/// A bash row drops its workspace cd from the one-line summary while the
/// record input keeps the complete command for the detail level.
#[test]
fn test_bash_detail_keeps_cd() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "run".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "b2".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "cd /elsewhere/leaf && cargo test"}),
            },
        ),
        ev(
            120,
            SessionEvent::ToolResult {
                call_id: "b2".into(),
                output: serde_json::json!({"success": false, "exit_code": 1, "stderr": "boom"}),
                duration_ms: 40,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let tool = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Tool)
        .expect("the call is a record");
    assert_eq!(tool.summary, "$ @leaf cargo test → exit 1: boom");
    assert!(
        tool.input
            .as_deref()
            .is_some_and(|input| input.contains("cd /elsewhere/leaf && cargo test")),
        "the detail input keeps the full command: {:?}",
        tool.input
    );
}

/// A model step that only issued calls names the tools on its row instead of
/// standing empty until the next reply.
#[test]
fn test_model_row_lists_tools() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            },
        ),
        ev(
            120,
            SessionEvent::ToolCall {
                call_id: "c2".into(),
                tool: "read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let model = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Model)
        .expect("the step is a record");
    assert_eq!(model.summary, "→ bash, read");
}

/// Reply text that begins with an arrow is reply text, not the tool list the
/// row writes for a call with no prose.
#[test]
fn test_model_row_keeps_arrow() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::AssistantMessage {
                text: "→ this is the reply".into(),
                thinking: None,
            },
        ),
        ev(
            120,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "ls"}),
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let model = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Model)
        .expect("the step is a record");
    assert_eq!(model.summary, "→ this is the reply");
}

/// A write result without reported line or byte counts states only what it
/// knows instead of claiming zero.
#[test]
fn test_write_row_omits_counts() {
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "write".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::ToolCall {
                call_id: "w1".into(),
                tool: "write".into(),
                input: serde_json::json!({"path": "note.txt"}),
            },
        ),
        ev(
            120,
            SessionEvent::ToolResult {
                call_id: "w1".into(),
                output: serde_json::json!({"path": "note.txt"}),
                duration_ms: 3,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let tool = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Tool)
        .expect("the call is a record");
    assert_eq!(tool.summary, "note.txt");
}

/// A hook verdict that is not a denial did not fail. Rendering an observation or
/// an injection as a red error would report a failure the hook never produced.
#[test]
fn test_hook_verdict_neutral() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::HookSignal {
                event: Default::default(),
                verdict: HookVerdictKind::Observe,
                error: None,
                reason: "noted".into(),
                hook_name: "audit".into(),
                tool_name: None,
                triggered_event: None,
                turn: None,
                call_in_turn: None,
            },
        ),
        ev(
            120,
            SessionEvent::HookSignal {
                event: Default::default(),
                verdict: HookVerdictKind::Deny,
                error: None,
                reason: "no backticks".into(),
                hook_name: "style".into(),
                tool_name: None,
                triggered_event: None,
                turn: None,
                call_in_turn: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let observed = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.name.as_deref() == Some("audit"))
        .expect("the observation is recorded");
    assert_eq!(
        observed.kind,
        TrajectoryRecordKind::Hook,
        "an observation is not an error"
    );
    assert_eq!(observed.outcome, RecordOutcome::Ok);
    let denied = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.name.as_deref() == Some("style"))
        .expect("the denial is recorded");
    assert_eq!(denied.kind, TrajectoryRecordKind::Error);
    assert_eq!(
        denied.outcome,
        RecordOutcome::Blocked,
        "a denial blocks work; it is not a failed execution"
    );
    assert_eq!(denied.failures, 0);
}

/// A spawn written before the trigger field existed carries an empty source,
/// which a replay reads as a model trigger. The delegation's own tool call must
/// still be suppressed, or the same work shows twice.
#[test]
fn test_delegation_legacy_hides_tool() {
    let events = vec![
        ev(
            100,
            SessionEvent::UserInput {
                text: "explore".into(),
            },
        ),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            108,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "agent".into(),
                input: serde_json::json!({"type": "explore"}),
            },
        ),
        ev(
            110,
            SessionEvent::SubagentSpawn {
                child_session_id: "child-1".into(),
                subagent_type: "explore".into(),
                prompt_summary: "find it".into(),
                isolation: "worktree".into(),
                policy: "read-only".into(),
                trigger_source: String::new(),
                run_in_background: false,
            },
        ),
        ev(
            900,
            SessionEvent::SubagentReturn {
                child_session_id: "child-1".into(),
                status: "completed".into(),
                summary: "done".into(),
                result_ref: "child-1".into(),
                input_tokens: 10,
                output_tokens: 1,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: true,
                tool_calls: 0,
                tool_failures: 0,
                duration_ms: 0,
                ledger_measured: true,
                orphaned: false,
                cut_axis: None,
                soft_wrapped: None,
                wrap_rescued: None,
                effective_tokens: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    assert_eq!(
        records_of(&events, turn.n)
            .iter()
            .filter(|r| r.kind == TrajectoryRecordKind::Tool)
            .count(),
        0,
        "the delegation's tool call is suppressed by position"
    );
    assert_eq!(
        records_of(&events, turn.n)
            .iter()
            .filter(|r| r.kind == TrajectoryRecordKind::Agent)
            .count(),
        1
    );
}

/// A return whose spawn sits outside the loaded window is still shown, rather
/// than dropped without trace.
#[test]
fn test_agent_return_shown() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            900,
            SessionEvent::SubagentReturn {
                child_session_id: "child-9".into(),
                status: "completed".into(),
                summary: "done".into(),
                result_ref: "child-9".into(),
                input_tokens: 10,
                output_tokens: 1,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: true,
                tool_calls: 0,
                tool_failures: 0,
                duration_ms: 0,
                ledger_measured: true,
                orphaned: false,
                cut_axis: None,
                soft_wrapped: None,
                wrap_rescued: None,
                effective_tokens: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let agents: Vec<_> = records_of(&events, turn.n)
        .into_iter()
        .filter(|r| r.kind == TrajectoryRecordKind::Agent)
        .collect();
    assert_eq!(agents.len(), 1, "the return is not dropped");
    assert!(agents[0].summary.contains("child-9"));
}

/// An unrecognised delegation status is unknown, not a success.
#[test]
fn test_agent_unknown_status() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::SubagentSpawn {
                child_session_id: "child-1".into(),
                subagent_type: "explore".into(),
                prompt_summary: "p".into(),
                isolation: "worktree".into(),
                policy: "read-only".into(),
                trigger_source: "model:c1".into(),
                run_in_background: false,
            },
        ),
        ev(
            900,
            SessionEvent::SubagentReturn {
                child_session_id: "child-1".into(),
                status: "timeout".into(),
                summary: String::new(),
                result_ref: "child-1".into(),
                input_tokens: 10,
                output_tokens: 1,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: true,
                tool_calls: 0,
                tool_failures: 0,
                duration_ms: 0,
                ledger_measured: true,
                orphaned: false,
                cut_axis: None,
                soft_wrapped: None,
                wrap_rescued: None,
                effective_tokens: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let agent = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Agent)
        .expect("the delegation is a record");
    assert_eq!(
        agent.outcome,
        RecordOutcome::Failed,
        "a timeout is a failure"
    );
}

/// A delegation that reports its child tool calls and failures folds them into
/// the parent turn's counts and appends the call count to the agent record
/// summary.
#[test]
fn test_subagent_return_folds_calls() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::SubagentSpawn {
                child_session_id: "child-91".into(),
                subagent_type: "verify".into(),
                prompt_summary: "audit".into(),
                isolation: "worktree".into(),
                policy: "read-only".into(),
                trigger_source: "model:c1".into(),
                run_in_background: false,
            },
        ),
        ev(
            110,
            SessionEvent::SubagentReturn {
                child_session_id: "child-91".into(),
                status: "completed".into(),
                summary: "all checks green".into(),
                result_ref: "child-91".into(),
                input_tokens: 2_800_000,
                output_tokens: 12_000,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: true,
                tool_calls: 91,
                tool_failures: 2,
                duration_ms: 4200,
                ledger_measured: true,
                orphaned: false,
                cut_axis: None,
                soft_wrapped: None,
                wrap_rescued: None,
                effective_tokens: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    assert_eq!(turn.tool_count, 91, "child tool calls fold into the turn");
    assert_eq!(turn.tool_fail, 2, "child failures fold into the turn");
    let agent = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Agent)
        .expect("the delegation is a record");
    assert!(
        agent.summary.contains("(91 calls · 2 failed)"),
        "the agent record states the child call count: {}",
        agent.summary
    );
    assert_eq!(
        agent.duration_ms, 4200,
        "child duration used when timestamps match"
    );
}

/// A return whose writer could not read the child's log carries zeroes nobody
/// measured, so the pane leaves them out: the turn reports what ran, and the
/// session header, which applies the same gate, cannot disagree with it.
#[test]
fn test_unmeasured_child_not_counted() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::SubagentSpawn {
                child_session_id: "child-92".into(),
                subagent_type: "verify".into(),
                prompt_summary: "audit".into(),
                isolation: "worktree".into(),
                policy: "read-only".into(),
                trigger_source: "model:c1".into(),
                run_in_background: false,
            },
        ),
        ev(
            110,
            SessionEvent::SubagentReturn {
                child_session_id: "child-92".into(),
                status: "interrupted".into(),
                summary: "the host stopped".into(),
                result_ref: "child-92".into(),
                input_tokens: 0,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                input_reported: false,
                cache_read_reported: false,
                cache_write_reported: false,
                tool_calls: 91,
                tool_failures: 2,
                duration_ms: 4200,
                ledger_measured: false,
                orphaned: true,
                cut_axis: None,
                soft_wrapped: None,
                wrap_rescued: None,
                effective_tokens: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    // The interrupted run is the delegation's one failure; the child's
    // unmeasured counts add nothing.
    assert_eq!(turn.tool_count, 0, "an unmeasured ledger is not a zero");
    assert_eq!(turn.tool_fail, 1);
    assert_eq!(
        view.tool_calls, 0,
        "the session header applies the same gate as the turn row"
    );
    assert_eq!(view.failures, 1);
}

/// Model calls are numbered inside their turn, so a multi-call turn reads as a
/// sequence rather than as interchangeable rows.
#[test]
fn test_model_calls_are_numbered() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::AssistantMessage {
                text: "a".into(),
                thinking: None,
            },
        ),
        ev(
            200,
            SessionEvent::TurnStarted {
                turn: 2,
                call_in_turn: 0,
            },
        ),
        ev(
            210,
            SessionEvent::AssistantMessage {
                text: "b".into(),
                thinking: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let ordinals: Vec<u32> = records_of(&events, turn.n)
        .into_iter()
        .filter(|r| r.kind == TrajectoryRecordKind::Model)
        .map(|r| r.ordinal)
        .collect();
    assert_eq!(ordinals, vec![1, 2], "the calls are numbered in order");
}

/// A call that produced a reply is complete even when no timing was recorded,
/// so it does not stay pending forever.
#[test]
fn test_reply_completes_model_call() {
    let events = vec![
        ev(100, SessionEvent::UserInput { text: "go".into() }),
        ev(
            105,
            SessionEvent::TurnStarted {
                turn: 1,
                call_in_turn: 0,
            },
        ),
        ev(
            110,
            SessionEvent::AssistantMessage {
                text: "answer".into(),
                thinking: None,
            },
        ),
    ];
    let view = build_view(&events, "test", 0);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    let model = records_of(&events, turn.n)
        .into_iter()
        .find(|r| r.kind == TrajectoryRecordKind::Model)
        .expect("the call is a record");
    assert_eq!(model.outcome, RecordOutcome::Ok);
}

/// A turn opened by a non-boundary event still gets a number, so a windowed read
/// that starts mid-run cannot label it turn zero.
#[test]
fn test_turn_opened_by_content() {
    let events = vec![ev(
        100,
        SessionEvent::AssistantMessage {
            text: "mid-run".into(),
            thinking: None,
        },
    )];
    let view = build_view(&events, "test", 0);
    assert_eq!(view.total_turns, 1);
    let turn = match &view.rows[0] {
        TrajectoryRow::Turn(t) => t,
        _ => unreachable!(),
    };
    assert_eq!(turn.n, 1, "a turn is never numbered zero");
}

/// A window can start mid-run, where the first event is content rather than a
/// user input. The turn it belongs to is still opened by an event, and that
/// event is where the turn's identity comes from: an empty key would name no
/// turn at all.
#[test]
fn test_content_turn_has_key() {
    let opening = ev(
        100,
        SessionEvent::AssistantMessage {
            text: "mid-run".into(),
            thinking: None,
        },
    );
    let opening_id = opening.id.to_string();
    let view = build_view(&[opening], "test", 0);
    match &view.rows[0] {
        TrajectoryRow::Turn(turn) => assert_eq!(
            turn.key.as_str(),
            opening_id,
            "the turn takes the id of the event that opened it"
        ),
        _ => panic!("a turn row"),
    }
}

/// The same holds for a tool call, which is the other way a window can open
/// mid-run, and for a turn that a later user input flushes: the content-opened
/// turn is numbered, not left at zero.
#[test]
fn test_tool_turn_is_numbered() {
    let opening = ev(
        100,
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "echo hi"}),
        },
    );
    let opening_id = opening.id.to_string();
    let input = ev(
        200,
        SessionEvent::UserInput {
            text: "next".into(),
        },
    );
    let input_id = input.id.to_string();
    let view = build_view(&[opening, input], "test", 0);
    let turns: Vec<(usize, &str)> = view
        .rows
        .iter()
        .filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some((turn.n, turn.key.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        turns,
        vec![(1, opening_id.as_str()), (2, input_id.as_str())],
        "the content-opened turn is first and numbered: {:?}",
        turns
    );
}
