//! Emit-wiring tests for the durable per-turn usage event.
//!
//! TurnUsage lands once per real provider round-trip (including length-
//! recovery retries, which burn real tokens), co-located with the in-memory
//! record_turn update. These tests pin the durable shape so resume / export
//! / the self-evolution re-reads see the real per-turn cost, not the
//! default-zero wire type.

use super::length::ScriptRawProvider;
use super::*;
use super::{GuardedTool, HangingProvider, runner_with};
use crate::provider::test_support::FakeProvider;
use houyicoder_context::SessionEvent;
use houyicoder_protocol::llm::{CompletionResponse, EffortLevel, LlmEvent, OutputItem, Usage};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

fn usage_response() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage {
            input_tokens: 1000,
            output_tokens: 500,
            total_tokens: 1500,
            non_cached_input_tokens: 150,
            cache_read_input_tokens: 800,
            cache_write_input_tokens: 50,
            reasoning_tokens: 100,
            ..Default::default()
        },
        model: "stub-model".into(),
        finish_reason: None,
    }
}

/// A High pick on a dialect model lands on the durable TurnUsage: the turn
/// is attributed to the effort the request actually carried, so /trajectory
/// does not silently under-report what ran.
#[tokio::test]
async fn test_usage_records_effort() {
    let p = Arc::new(FakeProvider::new(vec![usage_response()]));
    let runner = runner_with(p, ToolRegistry::new());
    let mut pick = InferenceConfig::for_model("qwen3.7-max".into(), true);
    pick.effort = Some(EffortLevel::High);
    runner.apply_inference(pick);
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.unwrap();
    let events = runner.store().replay(session).await.expect("replay");
    let effort = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::TurnUsage { effort, .. } => Some(effort.clone()),
            _ => None,
        })
        .expect("a TurnUsage event lands per turn");
    assert_eq!(effort.as_deref(), Some("high"));
}

/// A pick on a model that speaks no effort dialect sends no effort parameter,
/// so the TurnUsage records None rather than the stale in-session pick.
#[tokio::test]
async fn test_usage_skips_effort() {
    let p = Arc::new(FakeProvider::new(vec![usage_response()]));
    let runner = runner_with(p, ToolRegistry::new());
    let mut pick = InferenceConfig::for_model("deepseek-chat".into(), true);
    pick.effort = Some(EffortLevel::High);
    runner.apply_inference(pick);
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.unwrap();
    let events = runner.store().replay(session).await.expect("replay");
    let effort = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::TurnUsage { effort, .. } => Some(effort.clone()),
            _ => None,
        })
        .expect("a TurnUsage event lands per turn");
    assert_eq!(effort, None, "no dialect, no parameter, no record");
}

#[tokio::test]
async fn test_turn_usage_records_cost() {
    let p = Arc::new(FakeProvider::new(vec![usage_response()]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.unwrap();
    let events = runner.store().replay(session).await.expect("replay");
    let usage_ev = events
        .iter()
        .find(|e| matches!(e.event, SessionEvent::TurnUsage { .. }))
        .expect("a TurnUsage event lands per turn");
    match &usage_ev.event {
        SessionEvent::TurnUsage {
            turn,
            call_in_turn,
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_write_input_tokens,
            reasoning_tokens,
            model,
            recovery,
            ..
        } => {
            assert_eq!(*turn, 1, "one drive-loop turn => turn 1");
            assert_eq!(*call_in_turn, 1, "single call this turn");
            assert_eq!(*input_tokens, 1000);
            assert_eq!(*output_tokens, 500);
            assert_eq!(*cache_read_input_tokens, 800);
            assert_eq!(*cache_write_input_tokens, 50);
            assert_eq!(*reasoning_tokens, 100);
            assert_eq!(model, "test");
            // A non-retry terminal call: recovery false.
            assert!(!*recovery, "terminal call must not be flagged recovery");
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn test_usage_one_per_turn() {
    // Two turns (tool call then final) => exactly two TurnUsage events, one
    // per model call. Guards against double-emit on the recovery path or a
    // missed emit when the turn carries tool calls.
    let tool_turn = CompletionResponse {
        output: vec![
            OutputItem::Text {
                text: "let me echo".into(),
            },
            OutputItem::ToolCall {
                id: "c1".into(),
                name: "echo".into(),
                input: serde_json::json!({"x": 1}),
            },
        ],
        usage: Usage {
            input_tokens: 100,
            output_tokens: 10,
            total_tokens: 110,
            non_cached_input_tokens: 100,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            ..Default::default()
        },
        model: "stub-model".into(),
        finish_reason: None,
    };
    let final_turn = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "all done".into(),
        }],
        usage: Usage {
            input_tokens: 200,
            output_tokens: 20,
            total_tokens: 220,
            non_cached_input_tokens: 200,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            ..Default::default()
        },
        model: "stub-model".into(),
        finish_reason: None,
    };
    let p = Arc::new(FakeProvider::new(vec![tool_turn, final_turn]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("echo")));
    let runner = runner_with(p, tools);
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.unwrap();
    let events = runner.store().replay(session).await.expect("replay");
    let count = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::TurnUsage { .. }))
        .count();
    assert_eq!(count, 2, "one TurnUsage per model call, not {count}");
}

#[tokio::test]
async fn test_recovery_retry_records_usage() {
    // A length-cut on call 1 (finish "length") fires the resume-direct
    // recovery loop: the partial reply + nudge append, then a re-call that
    // finishes "stop". Both calls burn real tokens, and the retry's input
    // grows (partial + nudge are appended before the re-call). Without
    // recording the retry path the worst offenders (long replies that retry
    // 1-3x) are the least visible in /cost + /trajectory — the exact blind
    // spot trajectory exists to surface. Pins: two TurnUsage events, the
    // retry flagged recovery=true and carrying the partial call's usage.
    let retry_usage = Usage {
        input_tokens: 1000,
        output_tokens: 500,
        total_tokens: 1500,
        non_cached_input_tokens: 200,
        cache_read_input_tokens: 800,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        ..Default::default()
    };
    let final_usage = Usage {
        input_tokens: 4000,
        output_tokens: 600,
        total_tokens: 4600,
        non_cached_input_tokens: 500,
        cache_read_input_tokens: 3500,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        ..Default::default()
    };
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "partial".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            LlmEvent::Finish {
                reason: "length".into(),
                usage: Some(retry_usage.clone()),
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: " done".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: Some(final_usage.clone()),
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.unwrap();
    let events = runner.store().replay(session).await.expect("replay");
    let turn_usages: Vec<&houyicoder_context::SessionLogEntry> = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::TurnUsage { .. }))
        .collect();
    assert_eq!(
        turn_usages.len(),
        2,
        "retry + terminal each record a TurnUsage",
    );
    // First TurnUsage is the retry (same logical turn 1, call_in_turn 1).
    // Both calls share turn=1 — the fix for the turn_count semantic: a
    // length-recovery retry is the SAME turn, not a new turn.
    match &turn_usages[0].event {
        SessionEvent::TurnUsage {
            turn,
            call_in_turn,
            input_tokens,
            recovery,
            ..
        } => {
            assert_eq!(*turn, 1, "retry stays on turn 1, not a new turn");
            assert_eq!(*call_in_turn, 1, "retry is the first round-trip");
            assert_eq!(*input_tokens, 1000);
            assert!(*recovery, "the retry call must be flagged recovery");
        }
        _ => unreachable!(),
    }
    // Second is the terminal success (turn 1, call_in_turn 2, recovery false).
    match &turn_usages[1].event {
        SessionEvent::TurnUsage {
            turn,
            call_in_turn,
            input_tokens,
            recovery,
            ..
        } => {
            assert_eq!(*turn, 1, "terminal stays on turn 1 too");
            assert_eq!(*call_in_turn, 2, "terminal is the second round-trip");
            assert_eq!(*input_tokens, 4000);
            assert!(!*recovery, "the terminal call must not be flagged recovery");
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn test_cancelled_records_no_usage() {
    // A stream cancelled mid-flight returns a turn that recorded no call,
    // before the record_turn sites (the retry + terminal arms both sit AFTER
    // the stream loop), so no TurnUsage lands and no cost/duration is recorded.
    // Pins that cancel
    // leaves no half-finished timing state: api_start is a per-'outer local
    // dropped on return, and record_turn (the only thing that writes timing)
    // never fires on the cancel path — consistent with "cancelled calls do
    // not record usage".
    let p = Arc::new(HangingProvider::new(vec![LlmEvent::StepStart { index: 0 }]));
    let runner = Arc::new(runner_with(p.clone(), ToolRegistry::new()));
    p.abort_at_tail(&runner);
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    let result = timeout(Duration::from_secs(2), task)
        .await
        .expect("run resolves on abort within 2s")
        .expect("run task")
        .expect("run ok");
    assert!(
        matches!(result.outcome, RunOutcome::Interrupted(_)),
        "expected Interrupted, got {:?}",
        result.outcome
    );
    let events = runner.store().replay(session).await.expect("replay");
    let turn_usages = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::TurnUsage { .. }))
        .count();
    assert_eq!(turn_usages, 0, "cancelled call must record no TurnUsage");
}

/// A provider that omits usage entirely (some OpenAI-compat streams do not
/// honor stream_options.include_usage) must not leave the turn's cost at a
/// silent zero: the locally-estimated token count substitutes, so the status
/// gauge's window footprint and the durable TurnUsage event both read the
/// real number. Before the fallback the status bar read 0% context forever
/// while /context (tiktoken) showed real numbers.
#[tokio::test]
async fn test_omitted_usage_estimate_fallback() {
    let p = Arc::new(ScriptRawProvider::new(vec![vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t1".into() },
        LlmEvent::TextDelta {
            id: "t1".into(),
            text: "done".into(),
        },
        LlmEvent::TextEnd { id: "t1".into() },
        LlmEvent::Finish {
            reason: "stop".into(),
            usage: None,
        },
    ]]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.unwrap();
    let events = runner.store().replay(session).await.expect("replay");
    let usage_ev = events
        .iter()
        .find(|e| matches!(e.event, SessionEvent::TurnUsage { .. }))
        .expect("a TurnUsage event lands per turn");
    match &usage_ev.event {
        SessionEvent::TurnUsage { input_tokens, .. } => {
            assert!(
                *input_tokens > 0,
                "omitted usage must fall back to the estimated token count, got {input_tokens}"
            );
        }
        _ => panic!("not a TurnUsage event"),
    }
    // The status gauge's source reads the same fallback, not a stale 0.
    let snap = runner.status_snapshot();
    assert!(
        snap.last_input_tokens > 0,
        "status snapshot last_input_tokens must read the estimate fallback, got {}",
        snap.last_input_tokens
    );
}

/// A turn asking for a call the user must approve, then a turn that answers.
fn guarded_then_answer() -> Vec<CompletionResponse> {
    vec![
        CompletionResponse {
            output: vec![OutputItem::ToolCall {
                id: "c1".into(),
                name: "guarded".into(),
                input: serde_json::json!({}),
            }],
            usage: Usage::default(),
            model: "stub-model".into(),
            finish_reason: None,
        },
        usage_response(),
    ]
}

/// A call released by an approval decision lands in the tool tally behind
/// /context: the resume that releases it folds the outcome through the same
/// count the dispatching turn uses. Left unfolded, every approved call is
/// invisible to the tally, which then reports fewer calls than the run made.
#[tokio::test]
async fn test_approved_call_counts() {
    let p = Arc::new(FakeProvider::new(guarded_then_answer()));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GuardedTool::new()));
    let runner = runner_with(p, tools);
    let session = SessionId::new();
    let paused = runner.run(session, "go".into()).await.expect("run ok");
    let approvals = match paused.outcome {
        RunOutcome::Interruption(a) => a,
        other => panic!("expected the call to await approval, got {other:?}"),
    };
    assert_eq!(approvals.len(), 1);
    let before = runner.status_snapshot();
    assert_eq!(
        before.tool_calls, 0,
        "a call still waiting on a decision has not run"
    );
    let decisions = vec![ApprovalDecision::approve(&approvals[0].call_id)];
    runner.resume(session, &decisions).await.expect("resume ok");
    let after = runner.status_snapshot();
    assert_eq!(after.tool_calls, 1, "the released call counts as one call");
    assert_eq!(after.tool_success, 1, "an approved call that ran counts ok");
    assert_eq!(after.tool_errors, 0, "and not as an error");
}

/// A rejected call counts as a call but as neither outcome: nothing ran, so
/// it is not a success, and the user declining is not a tool failure. The
/// tally still holds every call the model emitted.
#[tokio::test]
async fn test_rejected_call_counts_neither() {
    let p = Arc::new(FakeProvider::new(guarded_then_answer()));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GuardedTool::new()));
    let runner = runner_with(p, tools);
    let session = SessionId::new();
    let paused = runner.run(session, "go".into()).await.expect("run ok");
    let approvals = match paused.outcome {
        RunOutcome::Interruption(a) => a,
        other => panic!("expected the call to await approval, got {other:?}"),
    };
    let decisions = vec![ApprovalDecision::reject(&approvals[0].call_id)];
    runner.resume(session, &decisions).await.expect("resume ok");
    let after = runner.status_snapshot();
    assert_eq!(
        after.tool_calls, 1,
        "a rejected call still counts as a call"
    );
    assert_eq!(after.tool_errors, 0, "declining is not a tool failure");
    assert_eq!(after.tool_success, 0, "nothing ran, so nothing succeeded");
}
