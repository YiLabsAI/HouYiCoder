//! Tests for the session-wide trajectory summary: what each event folds in,
//! what the turn bookkeeping reports, and what a read costs.

use super::*;
use houyicoder_context::{EventId, RecapSource, RecapUsage, RunCompletionStatus, SessionId};

fn entry(ts: u64, event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts,
        prev_hash: None,
        event,
    }
}

fn usage(ts: u64, input: u64, output: u64, model: &str) -> SessionLogEntry {
    entry(
        ts,
        SessionEvent::TurnUsage {
            turn: 1,
            call_in_turn: 1,
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: input / 2,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            model: model.into(),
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

fn timing(ts: u64, total_ms: u64, ttft_ms: u64, decode_ms: u64) -> SessionLogEntry {
    entry(
        ts,
        SessionEvent::ModelStepTiming {
            turn: 1,
            step: 1,
            total_ms,
            ttft_ms: Some(ttft_ms),
            decode_ms: Some(decode_ms),
            reasoning_ms: None,
            response_ms: None,
            prepare_ms: None,
            headers_ms: None,
            request_bytes: None,
        },
    )
}

fn fold(events: &[SessionLogEntry]) -> TrajectorySummary {
    let mut state = TrajectorySummaryState::default();
    for event in events {
        state.record(event);
    }
    state.snapshot()
}

/// One measured child return carrying the given cumulative totals.
fn measured_return(ts: u64, child: &str, calls: u32, failures: u32) -> SessionLogEntry {
    measured_return_tokens(ts, child, calls, failures, 0)
}

/// One measured child return carrying cumulative tool counts and that leg's
/// own input-token spend, so a test can assert the tokens sum across legs.
fn measured_return_tokens(
    ts: u64,
    child: &str,
    calls: u32,
    failures: u32,
    input_tokens: u64,
) -> SessionLogEntry {
    entry(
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

#[test]
fn test_empty_is_unknown() {
    let summary = fold(&[]);
    assert_eq!(summary.total_turns, 0);
    assert!(!summary.usage.totals_known, "no turn reported anything");
    assert_eq!(summary.timing.ttft_samples, 0);
    assert_eq!(summary.models_used, 0);
}

#[test]
fn test_totals_fold() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 100, 20, "m"),
        usage(20, 50, 5, "m"),
        entry(
            30,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert_eq!(summary.total_turns, 1);
    assert_eq!(summary.usage.input_tokens, 150);
    assert_eq!(summary.usage.output_tokens, 25);
    assert_eq!(summary.usage.cache_read_tokens, 75);
    assert!(summary.usage.totals_known, "the turn reported usage");
    assert_eq!(summary.models_used, 1);
    assert_eq!(summary.single_model.as_deref(), Some("m"));
    assert_eq!(summary.duration_ms, 30);
}

/// The spend of a compaction pass, written by the runner between turns.
fn compaction_spend(ts: u64, input: u64, output: u64) -> SessionLogEntry {
    entry(
        ts,
        SessionEvent::TurnUsage {
            turn: 0,
            call_in_turn: 0,
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            model: "compact-model".into(),
            recovery: false,
            effort: None,
            input_reported: true,
            cache_read_reported: false,
            cache_write_reported: false,
            cas_recorded: true,
            compaction: true,
        },
    )
}

/// A compaction pass bills the session's account: its tokens join the same
/// totals the model calls report.
#[test]
fn test_compaction_spend_joins_account() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(9, 100, 20, "m"),
        compaction_spend(10, 900, 40),
        entry(
            20,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert_eq!(
        summary.usage.input_tokens, 1000,
        "the pass's input adds to the session account"
    );
    assert_eq!(summary.usage.output_tokens, 60, "and its output");
    assert!(
        summary.usage.totals_known,
        "the measured call keeps the totals a real figure"
    );
}

/// A compaction pass is not a call inside a turn, so it does not stand in for
/// a turn that reached its end without reporting usage.
#[test]
fn test_lone_compaction_spend_unknown() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        compaction_spend(4, 900, 40),
        entry(
            10,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert_eq!(
        summary.usage.input_tokens, 900,
        "the spend is still counted"
    );
    assert!(
        !summary.usage.totals_known,
        "the turn never reported its own usage"
    );
}

/// A turn that reaches its end without usage leaves the session total a lower
/// bound. Two model calls in the first turn must not stand in for the second
/// A turn that never reported usage does not clear the totals when another
/// turn did. The measured turn keeps the session sum a real figure rather
/// than an unknown, which is what a count comparison would do.
#[test]
fn test_partial_usage_still_shown() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 100, 20, "m"),
        usage(11, 100, 20, "m"),
        entry(20, SessionEvent::UserInput { text: "b".into() }),
        entry(
            30,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert_eq!(summary.total_turns, 2);
    assert!(
        summary.usage.totals_known,
        "a measured turn keeps the totals known even though another never reported"
    );
}

/// A session with several measured turns keeps their summed totals even when
/// another turn was interrupted before the model answered and a child ended
/// without a model call. The silent turns spent nothing measurable, so they
/// do not clear the headline the way a count-comparison once did.
#[test]
fn test_interrupted_turn_keeps_totals() {
    let mut events = Vec::new();
    for i in 0..5u64 {
        events.push(entry(i * 10, SessionEvent::UserInput { text: "t".into() }));
        events.push(usage(i * 10 + 5, 100, 20, "m"));
        events.push(entry(
            i * 10 + 6,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ));
    }
    // A sixth turn interrupted before the model answered.
    events.push(entry(60, SessionEvent::UserInput { text: "x".into() }));
    events.push(entry(
        61,
        SessionEvent::RunCompleted {
            ms: Some(1),
            outcome: None,
            reasoning_ms: None,
            completed_at_ms: None,
        },
    ));
    // A child that ended without a model call.
    events.push(entry(
        62,
        SessionEvent::SubagentSpawn {
            child_session_id: "c".into(),
            subagent_type: "explore".into(),
            prompt_summary: String::new(),
            isolation: String::new(),
            policy: String::new(),
            trigger_source: String::new(),
            run_in_background: false,
        },
    ));
    events.push(entry(
        63,
        SessionEvent::SubagentReturn {
            child_session_id: "c".into(),
            status: "interrupted".into(),
            summary: String::new(),
            result_ref: "c".into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: false,
            cache_read_reported: false,
            cache_write_reported: false,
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
    ));
    let summary = fold(&events);
    assert!(
        summary.usage.totals_known,
        "the five measured turns keep the totals known"
    );
    assert_eq!(summary.usage.input_tokens, 500, "the measured input sums");
    assert_eq!(summary.usage.output_tokens, 100, "the measured output sums");
    assert_eq!(
        summary.usage.cache_read_tokens, 250,
        "the measured cache-read sums"
    );
}

/// An open turn has not reported usage yet, so the session total is a lower
/// bound while it runs.
#[test]
fn test_open_turn_is_unknown() {
    let events = vec![entry(0, SessionEvent::UserInput { text: "a".into() })];
    assert!(!fold(&events).usage.totals_known);
}

/// A log that opens mid-run carries a turn the fold numbers, so the pane's
/// count and numbering do not start below what the session really ran.
#[test]
fn test_leading_partial_turn_counts() {
    let events = vec![
        usage(0, 10, 1, "m"),
        entry(10, SessionEvent::UserInput { text: "a".into() }),
        usage(20, 10, 1, "m"),
    ];
    let summary = fold(&events);
    assert_eq!(
        summary.total_turns, 2,
        "one numbered turn before the first user input, plus one after"
    );
}

/// A recap is written between turns, so a log that opens with one did not
/// open mid-run. Counting it as turn content would open a turn that reports
/// no usage and leave the session total a permanent lower bound.
#[test]
fn test_recap_skips_turn() {
    let events = vec![
        recap(0, Some(recap_figures(4, 1, 0))),
        entry(10, SessionEvent::UserInput { text: "a".into() }),
        usage(20, 10, 1, "m"),
    ];
    let summary = fold(&events);
    assert_eq!(summary.total_turns, 1, "the recap opened no turn");
    assert!(
        summary.usage.totals_known,
        "the one real turn reported its usage"
    );
}

/// A delegated child session's log opens with the record naming its parent,
/// written before the child's first prompt. It states where the session came
/// from, not work a turn did, so the child's first prompt is its first turn.
#[test]
fn test_lineage_record_skips_turn() {
    let events = vec![
        entry(
            0,
            SessionEvent::ChildDelegated {
                parent_session_id: "parent".into(),
                subagent_type: "general-purpose".into(),
            },
        ),
        entry(10, SessionEvent::UserInput { text: "a".into() }),
        usage(20, 10, 1, "m"),
    ];
    let summary = fold(&events);
    assert_eq!(summary.total_turns, 1, "the lineage record opened no turn");
    assert!(
        summary.usage.totals_known,
        "the one real turn reported its usage"
    );
}

/// A log that opens mid-run numbers its first stretch as a turn, so a turn
/// that reported no usage must leave the total unknown rather than looking
/// like a session that spent nothing.
#[test]
fn test_leading_partial_turn_unknown() {
    let events = vec![entry(
        0,
        SessionEvent::SubagentReturn {
            child_session_id: "child".into(),
            status: "completed".into(),
            summary: String::new(),
            result_ref: "child".into(),
            input_tokens: 100,
            output_tokens: 20,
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
    )];
    let summary = fold(&events);
    assert_eq!(summary.total_turns, 1, "the fold numbers it");
    assert!(
        !summary.usage.totals_known,
        "and it never reported usage for that turn"
    );
}

/// Distinct models are a session fact, not a page fact.
#[test]
fn test_models_span_the_session() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 10, 1, "qwen"),
        entry(20, SessionEvent::UserInput { text: "b".into() }),
        usage(30, 10, 1, "deepseek"),
    ];
    let summary = fold(&events);
    assert_eq!(summary.models_used, 2);
    assert!(
        summary.single_model.is_none(),
        "two models name no single one"
    );
}

#[test]
fn test_timing_folds() {
    let events = vec![timing(0, 1000, 200, 800), timing(10, 2000, 400, 1600)];
    let summary = fold(&events);
    assert_eq!(summary.timing.ttft_samples, 2);
    assert_eq!(
        summary.timing.ttft_avg_ms,
        Some(300),
        "the average is exact"
    );
    assert_eq!(summary.timing.model_ms, 3000);
    assert_eq!(summary.timing.decode_samples, 2);
}

/// A percentile reports the bucket that holds the rank, so it is an upper
/// bound rather than the exact sample.
#[test]
fn test_percentile_bucket_bounds() {
    let events: Vec<SessionLogEntry> = (0..100).map(|i| timing(i, 10, i * 10, 1)).collect();
    let summary = fold(&events);
    let p95 = summary.timing.ttft_p95_ms.expect("samples");
    // The 95th of 0, 10, ... 990 is 940, which sits in the 50 ms bucket
    // covering 900 to 950.
    assert_eq!(p95, 950, "the upper bound of the bucket holding the rank");
    assert!(!summary.timing.ttft_percentile_capped);
}

/// A latency beyond the wide range lands in the overflow bucket, and the read
/// says so instead of presenting the bound as the value.
#[test]
fn test_percentile_overflow_capped() {
    let events = vec![timing(0, 10, 900_000, 1)];
    let summary = fold(&events);
    assert_eq!(summary.timing.ttft_p95_ms, Some(600_000));
    assert!(summary.timing.ttft_percentile_capped);
}

#[test]
fn test_decode_speed() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 100, 500, "m"),
        timing(11, 1000, 100, 1000),
    ];
    let summary = fold(&events);
    let tps = summary.timing.decode_tok_per_sec.expect("decode span");
    assert!((tps - 500.0).abs() < 0.01, "500 tokens over 1s: {tps}");
}

fn result(call_id: &str, output: serde_json::Value, duration_ms: u64) -> SessionLogEntry {
    entry(
        0,
        SessionEvent::ToolResult {
            call_id: call_id.into(),
            output,
            duration_ms,
            started_at_ms: None,
            diff: None,
        },
    )
}

#[test]
fn test_semantic_exit_passes() {
    let events = vec![
        entry(
            0,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "grep foo bar"}),
            },
        ),
        result(
            "c1",
            serde_json::json!({"success": false, "exit_code": 1}),
            5,
        ),
    ];
    let summary = fold(&events);
    assert_eq!(summary.usage.failures, 0, "grep finding no match succeeded");
    assert_eq!(summary.timing.tool_ms, 5, "and its duration still counts");
}

#[test]
fn test_plain_failure_counts() {
    let events = vec![
        entry(
            0,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "false"}),
            },
        ),
        result(
            "c1",
            serde_json::json!({"success": false, "exit_code": 1}),
            5,
        ),
    ];
    assert_eq!(fold(&events).usage.failures, 1);
}

/// A call the runner answered without executing it is neither a success nor
/// a failure: the interruption text names why nothing ran, and counting it
/// as a failure would report an error that never happened.
#[test]
fn test_not_run_result_uncounted() {
    let events = vec![
        entry(
            0,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "cargo test"}),
            },
        ),
        result(
            "c1",
            serde_json::json!({"error": "interrupted by user", "not_run": true}),
            0,
        ),
    ];
    let usage = fold(&events).usage;
    assert_eq!(usage.failures, 0);
    assert_eq!(usage.successes, 0, "nothing ran, so nothing succeeded");
}

/// A call the user or a hook refused before it ran is a decision against the
/// call, not an execution: it stays out of both totals, so the summary does not
/// charge a policy refusal to execution failure.
#[test]
fn test_refused_result_uncounted() {
    let events = vec![
        entry(
            0,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "rm -rf build"}),
            },
        ),
        result(
            "c1",
            serde_json::json!({
                "error": "blocked by hook",
                "not_run": true,
                "refused": {"by": "hook", "verdict": "block"}
            }),
            0,
        ),
    ];
    let usage = fold(&events).usage;
    assert_eq!(usage.failures, 0);
    assert_eq!(usage.successes, 0, "a refusal ran nothing");
}

/// A result whose call the fold never saw is judged on the output alone, the
/// same rule the trajectory view applies to a windowed read.
#[test]
fn test_orphan_result_plain_rule() {
    let events = vec![
        result("c1", serde_json::json!({"success": false}), 0),
        result("c2", serde_json::json!({"error": "boom"}), 0),
    ];
    assert_eq!(fold(&events).usage.failures, 2);
}

/// A call's facts are held only until its result arrives, and the map is
/// capped so a long session's memory stays flat. A result whose call has been
/// evicted is judged on its output alone, the same rule a windowed read
/// applies.
#[test]
fn test_pending_calls_capped() {
    let mut state = TrajectorySummaryState::default();
    state.record(&entry(0, SessionEvent::UserInput { text: "a".into() }));
    for i in 0..(PENDING_CALLS_CAP + 50) {
        state.record(&entry(
            1,
            SessionEvent::ToolCall {
                call_id: format!("c{i}"),
                tool: "bash".into(),
                input: serde_json::json!({"command": "x"}),
            },
        ));
    }
    assert_eq!(
        state.pending_calls.len(),
        PENDING_CALLS_CAP,
        "the oldest calls are dropped once the cap is reached"
    );
    // The most recent call is still resolvable, so a late result keeps its
    // semantic-exit exemption.
    let latest = format!("c{}", PENDING_CALLS_CAP + 49);
    assert!(state.pending_calls.contains_key(&latest));
}

/// A result landing after its turn ended still resolves its call, so a
/// semantic exit keeps its exemption: the facts are held until the result
/// arrives rather than dropped at the turn boundary.
#[test]
fn test_late_result_keeps_exemption() {
    let mut state = TrajectorySummaryState::default();
    state.record(&entry(0, SessionEvent::UserInput { text: "a".into() }));
    state.record(&entry(
        1,
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "grep x"}),
        },
    ));
    // The turn closes before the result lands.
    state.record(&entry(
        2,
        SessionEvent::RunCompleted {
            ms: Some(1),
            outcome: None,
            reasoning_ms: None,
            completed_at_ms: None,
        },
    ));
    state.record(&result(
        "c1",
        serde_json::json!({"success": false, "exit_code": 1}),
        0,
    ));
    assert_eq!(
        state.snapshot().usage.failures,
        0,
        "grep finding no match succeeded even though its turn already ended"
    );
}

/// A result whose call has been evicted is judged on its output alone, the
/// same rule a windowed read applies.
#[test]
fn test_evicted_call_plain_rule() {
    let mut state = TrajectorySummaryState::default();
    for i in 0..(PENDING_CALLS_CAP + 1) {
        state.record(&entry(
            1,
            SessionEvent::ToolCall {
                call_id: format!("c{i}"),
                tool: "bash".into(),
                input: serde_json::json!({"command": "grep x"}),
            },
        ));
    }
    // c0 was evicted, so its semantic exit no longer resolves and the result
    // counts as a failure by the plain rule.
    state.record(&result(
        "c0",
        serde_json::json!({"success": false, "exit_code": 1}),
        0,
    ));
    assert_eq!(state.snapshot().usage.failures, 1);
}

/// A call keeps the command text the failure rule reads, reduced only when
/// holding it whole would be expensive.
#[test]
fn test_call_facts_keep_command() {
    let mut state = TrajectorySummaryState::default();
    state.record(&entry(
        0,
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "git diff --exit-code", "body": "x".repeat(1 << 20)}),
        },
    ));
    let facts = state.pending_calls.get("c1").expect("the call is held");
    assert_eq!(facts.command.as_deref(), Some("git diff --exit-code"));

    // A command carrying a body of its own is reduced to its command word.
    let mut long = TrajectorySummaryState::default();
    long.record(&entry(
        0,
        SessionEvent::ToolCall {
            call_id: "c2".into(),
            tool: "bash".into(),
            input: serde_json::json!({
                "command": format!("grep foo {}", "x".repeat(1 << 20)),
            }),
        },
    ));
    let facts = long.pending_calls.get("c2").expect("the call is held");
    assert_eq!(facts.command.as_deref(), Some("grep"));

    // A compound command has no command word, so nothing is exempted later.
    let mut compound = TrajectorySummaryState::default();
    compound.record(&entry(
        0,
        SessionEvent::ToolCall {
            call_id: "c3".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "grep x | head"}),
        },
    ));
    let facts = compound.pending_calls.get("c3").expect("the call is held");
    assert_eq!(facts.command, None);
}

/// The summary fold agrees with the transcript chip for a cd-led grep: the
/// leading-cd command is kept and the trailing grep's no-match reads as
/// success, so the header failure count is not inflated. A cd that failed
/// writes stderr and stays a failure.
#[test]
fn test_cd_grep_not_failure() {
    let call = entry(
        0,
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "cd /work && grep pat f"}),
        },
    );
    let ok = entry(
        10,
        SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: serde_json::json!({"success": false, "exit_code": 1, "stderr": ""}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        },
    );
    let summary = fold(&[call, ok]);
    assert_eq!(
        summary.usage.failures, 0,
        "a cd-led grep no-match is not a failure"
    );
    assert_eq!(summary.usage.tool_calls, 1);

    let cd_failed = entry(
        10,
        SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: serde_json::json!({
                "success": false, "exit_code": 1, "stderr": "cd: no such file"
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        },
    );
    let call = entry(
        0,
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "cd /missing && grep pat f"}),
        },
    );
    assert_eq!(
        fold(&[call, cd_failed]).usage.failures,
        1,
        "a cd into a missing directory writes stderr and stays a failure"
    );
}

/// The exit status git reports for a difference is the command's answer, not
/// a failure, so the header does not count it as one.
#[test]
fn test_fold_exempts_git_diff() {
    let mut state = TrajectorySummaryState::default();
    state.record(&entry(
        0,
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "git diff --exit-code"}),
        },
    ));
    state.record(&result(
        "c1",
        serde_json::json!({"success": false, "exit_code": 1}),
        0,
    ));
    let usage = state.snapshot().usage;
    assert_eq!(usage.failures, 0);
    assert_eq!(usage.successes, 1);
}

/// A repeated call id replaces its facts, so it must not also leave its old
/// place in the order queue: the queue would grow past the cap while the map
/// stayed small.
#[test]
fn test_duplicate_call_id_bounded() {
    let mut state = TrajectorySummaryState::default();
    for _ in 0..(PENDING_CALLS_CAP * 10) {
        state.record(&entry(
            1,
            SessionEvent::ToolCall {
                call_id: "same".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "grep x"}),
            },
        ));
    }
    assert_eq!(state.pending_calls.len(), 1);
    assert_eq!(
        state.pending_order.len(),
        1,
        "the queue holds one entry per live call, not one per event"
    );
}

/// A child that reached a terminal without reporting usage no longer clears
/// the session total when every parent turn reported its own usage. The
/// parent's measured turns keep the totals a real figure; the unmeasured
/// child is flagged separately.
#[test]
fn test_unmeasured_child_keeps_totals() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 100, 20, "m"),
        entry(
            20,
            SessionEvent::SubagentReturn {
                child_session_id: "child".into(),
                status: "completed".into(),
                summary: String::new(),
                result_ref: "child".into(),
                input_tokens: 0,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                input_reported: false,
                cache_read_reported: false,
                cache_write_reported: false,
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
        entry(
            30,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert!(summary.usage.subagent_unmeasured);
    assert!(
        summary.usage.totals_known,
        "the parent's measured turns keep the totals known even though a child reported nothing"
    );
}

/// A measured return contributes the child's figures to the session's tool
/// totals, so the gate on the unmeasured one is not constant-false: the child's
/// work reaches the header it was paid for.
#[test]
fn test_measured_ledger_counted() {
    let events = vec![entry(
        0,
        SessionEvent::SubagentReturn {
            child_session_id: "child".into(),
            status: "completed".into(),
            summary: String::new(),
            result_ref: "child".into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: false,
            cache_read_reported: false,
            cache_write_reported: false,
            tool_calls: 5,
            tool_failures: 2,
            duration_ms: 900,
            ledger_measured: true,
            orphaned: false,
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
        },
    )];
    let usage = fold(&events).usage;
    assert_eq!(usage.tool_calls, 5);
    assert_eq!(usage.failures, 2);
    assert_eq!(
        usage.successes, 3,
        "the calls the child did not report failing came back clean"
    );
}

/// A return whose writer could not measure the child carries no figures the
/// fold may count, so its zeroes stay out of the session's tool totals.
#[test]
fn test_unmeasured_ledger_not_counted() {
    let events = vec![entry(
        0,
        SessionEvent::SubagentReturn {
            child_session_id: "child".into(),
            status: "interrupted".into(),
            summary: String::new(),
            result_ref: "child".into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: false,
            cache_read_reported: false,
            cache_write_reported: false,
            tool_calls: 5,
            tool_failures: 2,
            duration_ms: 900,
            ledger_measured: false,
            orphaned: false,
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
        },
    )];
    let usage = fold(&events).usage;
    assert_eq!(usage.tool_calls, 0);
    // The interrupted run is one failure of the delegating call; the child's
    // unmeasured counts add nothing.
    assert_eq!(usage.failures, 1);
    assert_eq!(usage.successes, 0);
}

/// The headline account is what the whole session spent: the parent's calls
/// plus every child's. The delegated half also stays beside it, so a reader
/// that wants the child's contribution reads it rather than subtracting.
#[test]
fn test_total_includes_delegated() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 1_000, 100, "m"),
        child_return(20, 500, 50, true),
        entry(
            30,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert_eq!(
        summary.usage.input_tokens, 1_500,
        "the parent's calls and the child's together"
    );
    assert_eq!(summary.usage.output_tokens, 150);
    assert_eq!(
        summary.usage.cache_read_tokens, 750,
        "the child's cache-read count is in the session's, not only beside it"
    );
    assert_eq!(summary.usage.subagent.input_tokens, 500);
    assert!(summary.usage.provenance.cache_account_complete());
}

/// A child that did not report a field leaves the session's account partial
/// even when every parent turn reported: the account holds the child, so its
/// silence is a hole in the same account, and a reader that combined the two
/// halves itself would eventually read the total as complete.
#[test]
fn test_unreported_child_hides_share() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 1_000, 100, "m"),
        child_return(20, 0, 0, false),
        entry(
            30,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert!(
        !summary.usage.provenance.cache_account_complete(),
        "the child reported nothing, so the session's account is partial"
    );
    assert_eq!(
        summary.usage.input_tokens, 1_000,
        "an unmeasured child adds no tokens to the total"
    );
}

/// A child's durable return, reporting the counts it measured. A child that
/// reached a terminal without reporting leaves zeroes with the flags clear.
fn child_return(ts: u64, input: u64, output: u64, reported: bool) -> SessionLogEntry {
    entry(
        ts,
        SessionEvent::SubagentReturn {
            child_session_id: "child".into(),
            status: "completed".into(),
            summary: String::new(),
            result_ref: "child".into(),
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: input / 2,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: reported,
            cache_read_reported: reported,
            cache_write_reported: false,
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
    )
}

#[test]
fn test_delegated_usage_folds() {
    let events = vec![entry(
        0,
        SessionEvent::SubagentReturn {
            child_session_id: "child".into(),
            status: "completed".into(),
            summary: String::new(),
            result_ref: "child".into(),
            input_tokens: 100,
            output_tokens: 20,
            cache_read_input_tokens: 80,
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
    )];
    let summary = fold(&events);
    assert_eq!(summary.usage.subagent.calls, 1);
    assert_eq!(summary.usage.subagent.input_tokens, 100);
    assert!(!summary.usage.subagent_unmeasured);
}

#[test]
fn test_unmeasured_child_flagged() {
    let events = vec![entry(
        0,
        SessionEvent::SubagentReturn {
            child_session_id: "child".into(),
            status: "completed".into(),
            summary: String::new(),
            result_ref: "child".into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: false,
            cache_read_reported: false,
            cache_write_reported: false,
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
    )];
    assert!(fold(&events).usage.subagent_unmeasured);
}

fn recap(ts: u64, usage: Option<RecapUsage>) -> SessionLogEntry {
    entry(
        ts,
        SessionEvent::AwayRecap {
            text: "half done".into(),
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "small".into(),
            usage,
        },
    )
}

fn recap_figures(input: u64, output: u64, cache_read: u64) -> RecapUsage {
    RecapUsage {
        input_tokens: Some(input),
        output_tokens: Some(output),
        cache_read_input_tokens: Some(cache_read),
        cache_write_input_tokens: None,
        duration_ms: Some(900),
    }
}

/// A recap spends between turns, so its figures join the session account and
/// the headline reports them, while the turn counters and the model list stay
/// what the user's own turns made them.
#[test]
fn test_recap_usage_folds() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        usage(10, 1_000, 100, "m"),
        recap(20, Some(recap_figures(400, 20, 300))),
    ];
    let summary = fold(&events);
    assert_eq!(summary.usage.input_tokens, 1_400);
    assert_eq!(summary.usage.output_tokens, 120);
    assert_eq!(summary.usage.cache_read_tokens, 800);
    assert_eq!(summary.usage.recap.calls, 1);
    assert_eq!(summary.usage.recap.input_tokens, 400);
    assert_eq!(summary.usage.recap.duration_ms, Some(900));
    assert_eq!(summary.total_turns, 1, "a recap is not a turn");
    assert_eq!(
        summary.models_used, 1,
        "the recap model is not one the session ran"
    );
    assert!(summary.usage.totals_known);
}

/// A recap written without figures no longer clears the headline. The
/// measured turn keeps the totals a real figure; the unmeasured recap is
/// flagged separately.
#[test]
fn test_unmeasured_recap_keeps_totals() {
    let events = vec![usage(10, 1_000, 100, "m"), recap(20, None)];
    let summary = fold(&events);
    assert_eq!(summary.usage.recap.unmeasured_calls, 1);
    assert!(
        summary.usage.totals_known,
        "the measured turn keeps the totals known even though the recap reported nothing"
    );
}

/// A streaming delta advances the span but no counter: it is not durable, so
/// counting it would make a live session differ from the same session read
/// back.
#[test]
fn test_delta_moves_span_only() {
    let mut state = TrajectorySummaryState::default();
    state.record(&entry(0, SessionEvent::UserInput { text: "a".into() }));
    state.record(&usage(10, 100, 20, "m"));
    let before = state.snapshot();
    state.record(&entry(
        30,
        SessionEvent::AssistantTextDelta { text: "hi".into() },
    ));
    let after = state.snapshot();
    assert_eq!(after.duration_ms, 30, "the span reaches the delta");
    assert_eq!(after.usage.input_tokens, before.usage.input_tokens);
    assert_eq!(after.timing.model_ms, before.timing.model_ms);
    assert_eq!(after.total_turns, before.total_turns);
}

fn asked(ts: u64, call_id: &str) -> SessionLogEntry {
    entry(
        ts,
        SessionEvent::PermissionAsked {
            call_id: call_id.to_string(),
            tool: "bash".to_string(),
            tier: None,
        },
    )
}

fn verdict(ts: u64, call_id: &str, answer: PermissionVerdict, scope: &str) -> SessionLogEntry {
    entry(
        ts,
        SessionEvent::PermissionDecision {
            call_id: call_id.to_string(),
            tool: "bash".to_string(),
            verdict: answer,
            scope: scope.to_string(),
            validator: None,
            reason: None,
            tier: None,
            resolution: None,
        },
    )
}

#[test]
fn test_approval_distribution_folds() {
    let events = vec![
        asked(10, "a"),
        verdict(11, "a", PermissionVerdict::Approved, "once"),
        asked(20, "b"),
        verdict(21, "b", PermissionVerdict::Approved, "session"),
        asked(30, "c"),
        verdict(31, "c", PermissionVerdict::Approved, "workspace"),
        asked(40, "d"),
        verdict(41, "d", PermissionVerdict::Denied, "once"),
    ];
    let audit = fold(&events).approvals;
    assert_eq!(audit.cards, 4);
    assert_eq!(audit.approved_once, 1);
    assert_eq!(audit.approved_session, 1);
    assert_eq!(audit.approved_workspace, 1);
    assert_eq!(audit.denied, 1);
    assert_eq!(audit.unknown_outcome, 0);
}

/// A resumed session re-asks a call the user never answered, and a reconnect
/// re-draws the card of one that is still open. Neither is a second card, so
/// the count follows the call identity rather than the ask records.
#[test]
fn test_repeated_ask_counts_once() {
    let events = vec![
        asked(10, "a"),
        asked(20, "a"),
        verdict(21, "a", PermissionVerdict::Approved, "once"),
    ];
    let audit = fold(&events).approvals;
    assert_eq!(audit.cards, 1);
    assert_eq!(audit.approved_once, 1);
    assert_eq!(audit.unknown_outcome, 0);
}

#[test]
fn test_unanswered_ask_is_unknown() {
    let audit = fold(&[asked(10, "a")]).approvals;
    assert_eq!(audit.cards, 1);
    assert_eq!(audit.unknown_outcome, 1, "no verdict followed the card");
}

/// A log written before asks were recorded holds verdicts whose card record
/// is missing. The answer proves a card was drawn, so it counts as one and
/// never as an unknown outcome.
#[test]
fn test_verdict_without_ask_counts() {
    let audit = fold(&[verdict(10, "a", PermissionVerdict::Denied, "once")]).approvals;
    assert_eq!(audit.cards, 1);
    assert_eq!(audit.denied, 1);
    assert_eq!(audit.unknown_outcome, 0);
}

/// A verdict for one call must not stand in for another call's card: in a log
/// that mixes verdict-only records with recorded asks, the later unanswered
/// card is still a card, and still an outcome nobody stated.
#[test]
fn test_verdict_keeps_unanswered_card() {
    let events = vec![
        verdict(10, "a", PermissionVerdict::Denied, "once"),
        asked(20, "b"),
    ];
    let audit = fold(&events).approvals;
    assert_eq!(audit.cards, 2, "each call drew its own card");
    assert_eq!(audit.denied, 1);
    assert_eq!(
        audit.unknown_outcome, 1,
        "the later card was never answered"
    );
}

#[test]
fn test_turn_ends_classified() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        entry(
            1,
            SessionEvent::RunCompleted {
                ms: Some(5),
                outcome: Some(RunCompletionStatus::Completed),
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        entry(2, SessionEvent::UserInput { text: "b".into() }),
        entry(
            3,
            SessionEvent::TurnAborted {
                reason: "crash".into(),
            },
        ),
        entry(4, SessionEvent::UserInput { text: "c".into() }),
        entry(
            5,
            SessionEvent::RunCompleted {
                ms: Some(2),
                outcome: Some(RunCompletionStatus::Interrupted),
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        entry(6, SessionEvent::UserInput { text: "d".into() }),
        entry(
            7,
            SessionEvent::RunCompleted {
                ms: None,
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        entry(8, SessionEvent::UserInput { text: "e".into() }),
        entry(
            9,
            SessionEvent::RunCompleted {
                ms: Some(1),
                outcome: Some(RunCompletionStatus::TurnLimitReached),
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert_eq!(summary.total_turns, 5);
    let turns = summary.turns;
    // A cancelled turn writes a terminal record too, so the record type
    // alone cannot put it in the completion count; the stated ending does.
    assert_eq!(turns.completed, 1);
    assert_eq!(turns.interrupted, 2, "the abort and the recorded cancel");
    assert_eq!(turns.unfinished, 1, "a turn that stopped at the limit");
    assert_eq!(
        turns.unknown, 1,
        "a record with no stated ending is not a completion"
    );
}

/// A recovery re-drives an interrupted turn and writes a second terminal for
/// it, so the turn counts once, by the way it finally ended. Counting both
/// records would put the completed share over the turns that ran.
#[test]
fn test_redriven_turn_counts_completed() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        entry(
            1,
            SessionEvent::TurnAborted {
                reason: "process restart".into(),
            },
        ),
        entry(
            2,
            SessionEvent::RunCompleted {
                ms: Some(9),
                outcome: Some(RunCompletionStatus::Completed),
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        entry(3, SessionEvent::UserInput { text: "b".into() }),
    ];
    let turns = fold(&events).turns;
    assert_eq!(turns.completed, 1);
    assert_eq!(
        turns.interrupted, 0,
        "the interruption the turn recovered from is not a lost turn"
    );
}

#[test]
fn test_recovery_stub_keeps_share() {
    let events = vec![
        entry(0, SessionEvent::UserInput { text: "a".into() }),
        entry(
            1,
            SessionEvent::TurnUsage {
                turn: 1,
                call_in_turn: 1,
                input_tokens: 95_133,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_write_input_tokens: 0,
                reasoning_tokens: 0,
                model: "m".into(),
                recovery: true,
                effort: None,
                input_reported: false,
                cache_read_reported: false,
                cache_write_reported: false,
                cas_recorded: true,
                compaction: false,
            },
        ),
        usage(2, 1_000, 100, "m"),
        entry(
            3,
            SessionEvent::RunCompleted {
                ms: Some(10),
                outcome: Some(RunCompletionStatus::Completed),
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let summary = fold(&events);
    assert!(
        summary.usage.provenance.cache_account_complete(),
        "an unmeasured mid-stream recovery stub must not clear session cache provenance"
    );
    assert_eq!(
        summary.usage.input_tokens, 1_000,
        "the pre-retry estimated input is not double-counted beside the measured re-call"
    );
}

/// A child resumed across legs writes a second return whose cumulative tool
/// counts grew since the first. The fold counts only the growth, so a child
/// that ran 16 calls with 1 failure then 1 more call with 0 failures folds to
/// 17 calls and 1 failure, not the 33/2 that adding each cumulative produces.
/// The token fields are each leg's own spend, so they sum: 1000 + 1500. The
/// baseline lives in the summary state, so a resident window that trims the
/// prior return never loses it.
#[test]
fn test_resumed_child_counted_once() {
    let events = vec![
        measured_return_tokens(10, "child", 16, 1, 1000),
        measured_return_tokens(20, "child", 17, 1, 1500),
    ];
    let summary = fold(&events);
    let usage = summary.usage;
    assert_eq!(
        usage.tool_calls, 17,
        "the second return's growth is counted, not its full cumulative"
    );
    assert_eq!(usage.failures, 1);
    assert_eq!(
        usage.successes, 16,
        "the clean calls across both legs are 17 minus 1 failure"
    );
    assert_eq!(
        usage.subagent.input_tokens, 2500,
        "each leg's own token spend sums to the child's whole spend"
    );
    assert_eq!(
        usage.input_tokens, 2500,
        "the session total joins the summed child tokens"
    );
}

/// Two distinct children each contribute their own figures, and the per-child
/// baseline never crosses between them.
#[test]
fn test_distinct_children_folded() {
    let events = vec![
        measured_return(10, "child-a", 4, 1),
        measured_return(20, "child-b", 3, 0),
    ];
    let usage = fold(&events).usage;
    assert_eq!(usage.tool_calls, 7);
    assert_eq!(usage.failures, 1);
}

/// A launch result raises the session maximum from the number it carries.
#[test]
fn test_fold_reads_launch_number() {
    let events = vec![result("c1", serde_json::json!({"background_task": 7}), 1)];
    assert_eq!(fold(&events).max_background_task_id, 7);
}

/// A later output read raises the session maximum from the hash label, and a
/// child session id in the same field is ignored.
#[test]
fn test_fold_reads_task_number() {
    let events = vec![
        result("c1", serde_json::json!({"task_id": "#3"}), 1),
        result(
            "c2",
            serde_json::json!({"task_id": "#9", "status": "finished"}),
            1,
        ),
        result("c3", serde_json::json!({"task_id": "0f1e2d3c-child"}), 1),
    ];
    assert_eq!(fold(&events).max_background_task_id, 9);
}

/// A task notification raises the session maximum too, so a task launched
/// before a context clear and reported after it cannot be reused on resume.
#[test]
fn test_fold_reads_task_notification() {
    let events = vec![entry(
        10,
        SessionEvent::NotificationInjected {
            child_session_id: "task-12".into(),
            turn: 0,
            order: 0,
            topic: "task".into(),
            summary: "<task-notification id=\"task-12\">".into(),
            capture: None,
        },
    )];
    assert_eq!(fold(&events).max_background_task_id, 12);
}
