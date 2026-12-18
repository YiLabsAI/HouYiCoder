//! Extracted abort-during-tool-execution test. Kept in a separate file so
//! loop_tests.rs stays under the file-size gate.

use super::runner_with;
use super::*;
use crate::provider::test_support::FakeProvider;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_context::SessionEvent;
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::llm::{CompletionResponse, OutputItem, Usage};
use std::future::pending;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::timeout;

/// A concurrency-safe tool whose execute future never resolves. Proves the
/// run CancellationToken propagates into tool dispatch: without the
/// select!{cancelled => ...} race in execute_partitioned, a bare .await on
/// this pending future would hang the run forever on abort. With the race,
/// abort fires the token, the partition select! short-circuits to an
/// interrupted result, and the run resolves Interrupted.
struct HangingTool {
    name: String,
}
impl HangingTool {
    fn new() -> Self {
        Self {
            name: "hanging".into(),
        }
    }
}
impl Tool for HangingTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "a tool that never returns (its execute future is pending forever)"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            // Never resolves: the only way out is the partition-level
            // select!{cancelled => interrupted} race on abort.
            pending::<()>().await;
            Ok(serde_json::json!({"unreachable": true}))
        })
    }
    fn is_concurrency_safe(&self) -> bool {
        true
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn is_destructive(&self) -> bool {
        false
    }
}

/// Abort during TOOL EXECUTION (not the model stream) must resolve the run.
/// The CancellationToken propagates through resolve_turn -> execute_partitioned
/// into the partition select! that races each tool future against
/// cancellation. A HangingTool (pending execute future) would hang the run
/// forever on a bare .await; the select! short-circuits to an interrupted
/// result on abort.
#[tokio::test]
async fn test_abort_in_tool_dispatch() {
    let resp = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "hanging".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let p = Arc::new(FakeProvider::new(vec![resp]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(HangingTool::new()));
    let runner = Arc::new(runner_with(p, tools));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    // Let the run enter tool dispatch (model_call_stream returns a turn
    // carrying the tool call, resolve_turn reaches execute_partitioned, the
    // HangingTool future is polled and goes pending).
    for _ in 0..20 {
        yield_now().await;
    }
    runner.abort();
    // Without the select!{cancelled} race this await would hang forever (the
    // pending tool future never returns). A timeout makes the discrimination
    // explicit: the fix resolves promptly, the regression hangs.
    let result = timeout(Duration::from_secs(2), task)
        .await
        .expect("run resolved on abort within 2s (token reaches tool dispatch)")
        .expect("run task")
        .expect("run ok");
    assert!(
        matches!(result.outcome, RunOutcome::Interrupted(_)),
        "expected Interrupted, got {:?}",
        result.outcome
    );
    let events = runner.store().replay(session).await.expect("replay");
    // An interrupted tool result lands so the session stays lossless.
    let interrupted: Vec<_> = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::ToolResult { .. }))
        .collect();
    assert!(
        !interrupted.is_empty(),
        "an interrupted tool result lands for the hanging call"
    );
    for entry in interrupted {
        if let SessionEvent::ToolResult { started_at_ms, .. } = &entry.event {
            assert_eq!(
                *started_at_ms, None,
                "an interrupted call never ran, so it records no start"
            );
        }
    }
}

/// A tool that pauses on approval and, once approved, signals that it started
/// and then never returns. Proves the approval path races the call against the
/// run token: without that race a stop issued while an approved command runs
/// waits for the command to finish, so a long script ignores the key.
pub(crate) struct GuardedHangingTool {
    started: Arc<Notify>,
}
impl GuardedHangingTool {
    pub(crate) fn new(started: Arc<Notify>) -> Self {
        Self { started }
    }
}
impl Tool for GuardedHangingTool {
    fn name(&self) -> &str {
        "guarded_hanging"
    }
    fn description(&self) -> &str {
        "a guarded tool that signals its start, then never returns"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        let started = Arc::clone(&self.started);
        Box::pin(async move {
            started.notify_one();
            pending::<()>().await;
            Ok(serde_json::json!({"unreachable": true}))
        })
    }
    fn requires_approval(&self) -> bool {
        true
    }
    fn is_destructive(&self) -> bool {
        true
    }
}

/// A guarded call that records whether it ran. The call behind a stopped one
/// must never reach it.
struct GuardedProbeTool {
    ran: Arc<AtomicBool>,
}
impl Tool for GuardedProbeTool {
    fn name(&self) -> &str {
        "guarded_probe"
    }
    fn description(&self) -> &str {
        "a guarded tool that records being run"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        self.ran.store(true, Ordering::SeqCst);
        Box::pin(async { Ok(serde_json::json!({"ok": true})) })
    }
    fn requires_approval(&self) -> bool {
        true
    }
    fn is_destructive(&self) -> bool {
        true
    }
}

/// A stop issued while an APPROVED call runs must resolve the resume. The
/// approved call executes through the same dispatcher as any other, which
/// races it against the run token and drops the tool future on a stop; a bare
/// await on this pending future would keep the run alive until the command
/// finished. Without that race this test hangs to its timeout. The call
/// behind it must not start either — an approved batch stops whole.
#[tokio::test]
async fn test_abort_stops_approved_batch() {
    let resp = CompletionResponse {
        output: vec![
            OutputItem::ToolCall {
                id: "c1".into(),
                name: "guarded_hanging".into(),
                input: serde_json::json!({}),
            },
            OutputItem::ToolCall {
                id: "c2".into(),
                name: "guarded_probe".into(),
                input: serde_json::json!({}),
            },
        ],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let p = Arc::new(FakeProvider::new(vec![resp]));
    let started = Arc::new(Notify::new());
    let ran = Arc::new(AtomicBool::new(false));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GuardedHangingTool::new(started.clone())));
    tools.register(Arc::new(GuardedProbeTool { ran: ran.clone() }));
    let runner = Arc::new(runner_with(p, tools));
    let session = SessionId::new();
    let paused = runner.run(session, "run it".into()).await.expect("run");
    let approvals = match paused.outcome {
        RunOutcome::Interruption(a) => a,
        other => panic!("expected the guarded calls to pause for approval, got {other:?}"),
    };
    assert_eq!(approvals.len(), 2, "both guarded calls await a decision");
    let decisions: Vec<ApprovalDecision> = approvals
        .iter()
        .map(|a| ApprovalDecision::approve(&a.call_id))
        .collect();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.resume(session, &decisions).await });
    // Wait for the approved call to be executing, then stop: the outcome is
    // read off the interrupted result, not off a fixed sleep.
    started.notified().await;
    runner.abort();
    let resumed = timeout(Duration::from_secs(2), task)
        .await
        .expect("resume resolved after the stop")
        .expect("resume task")
        .expect("resume ok");
    assert!(
        matches!(resumed.outcome, RunOutcome::Interrupted(_)),
        "expected Interrupted, got {:?}",
        resumed.outcome
    );
    let events = runner.store().replay(session).await.expect("replay");
    let result_for = |want: &str| {
        events
            .iter()
            .find_map(|e| match &e.event {
                SessionEvent::ToolResult {
                    call_id, output, ..
                } if call_id == want => Some(output.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{want} landed a result"))
    };
    // The killed command's own output never becomes the result: the stop is
    // reported as an interruption.
    assert_eq!(
        result_for("c1"),
        serde_json::json!({"error": "interrupted by user", "not_run": true})
    );
    assert_eq!(
        result_for("c2"),
        serde_json::json!({"error": "interrupted by user", "not_run": true}),
        "the call behind the stopped one is reported interrupted"
    );
    assert!(
        !ran.load(Ordering::SeqCst),
        "the call behind the stopped one must not run"
    );
}

/// A concurrency-safe tool that completes at once. Exercises the
/// per-completion arm of the parallel exec batch (the group.next() -> Some
/// path), which HangingTool never reaches because its execute future never
/// resolves.
struct SafeProbeTool;
impl SafeProbeTool {
    fn new() -> Self {
        Self
    }
}
impl Tool for SafeProbeTool {
    fn name(&self) -> &str {
        "probe"
    }
    fn description(&self) -> &str {
        "a concurrency-safe tool that returns at once"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async move { Ok(serde_json::json!({"ran": input})) })
    }
    fn is_concurrency_safe(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn test_parallel_batch_streams() {
    // Two concurrency-safe calls in one turn both complete; each result
    // appends as the call finishes (the per-completion arm), and the run
    // continues to the next turn's final text. Guards against the old
    // join_all barrier, which held every result until the slowest call
    // returned — the live delta dumped the batch at once instead of
    // streaming each result as it landed.
    let resp1 = CompletionResponse {
        output: vec![
            OutputItem::ToolCall {
                id: "c1".into(),
                name: "probe".into(),
                input: serde_json::json!({"n": 1}),
            },
            OutputItem::ToolCall {
                id: "c2".into(),
                name: "probe".into(),
                input: serde_json::json!({"n": 2}),
            },
        ],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let resp2 = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let p = Arc::new(FakeProvider::new(vec![resp1, resp2]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(SafeProbeTool::new()));
    let runner = runner_with(p, tools);
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.unwrap();
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "run reached the final-text turn after both probes completed"
    );
    let events = runner.store().replay(session).await.unwrap();
    let has_result = |cid: &str| {
        events
            .iter()
            .any(|e| matches!(&e.event, SessionEvent::ToolResult { call_id, .. } if call_id == cid))
    };
    assert!(
        has_result("c1") && has_result("c2"),
        "both parallel calls landed results"
    );
}
