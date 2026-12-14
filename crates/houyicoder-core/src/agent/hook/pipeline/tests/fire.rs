//! Runtime fire-point tests: PreToolUse actually fires during a runner agent
//! run (not the make-check comment gate), a Deny verdict blocks the tool, the
//! model sees the blocked result losslessly, and the tool never executes.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_context::{
    MemoryEntry, MemoryError, MemoryScope, SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::llm::{CompletionResponse, OutputItem, Usage};
use houyicoder_protocol::tool::tool_result_refused;
use serde_json::Value;

use crate::agent::Runner;
use crate::agent::hook::HookPayload;
use crate::agent::hook::registry::HookRegistry;
use crate::agent::hook::{Hook, HookContext, HookError, HookEvent, HookSource, HookVerdict};
use crate::agent::tests::runner_with;
use crate::agent::{RunOutcome, ToolRegistry};
use crate::provider::test_support::FakeProvider;
use houyicoder_api::memory::{MemoryProvider, MemoryWriteOutcome};
use houyicoder_api::provider::ModelProvider;
use houyicoder_context::EventId;
use houyicoder_context::HookVerdictKind;
use std::sync::Mutex;

/// A tool that records each execution to a shared counter. Does not require
/// approval, so it travels the exec path where PreToolUse fires.
struct RecordingTool {
    name: String,
    ran: Arc<AtomicU8>,
}
impl RecordingTool {
    fn new(ran: Arc<AtomicU8>) -> Self {
        Self {
            name: "recordable".into(),
            ran,
        }
    }
}
impl Tool for RecordingTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "a tool that records execution"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(serde_json::json!({"ran": true, "input": input})) })
    }
}

/// A hook that denies the recordable tool on PreToolUse, allows everything
/// else. Project-sourced (the trust state defaults to Trusted so it fires).
struct DenyRecordableHook;
impl Hook for DenyRecordableHook {
    fn name(&self) -> &str {
        "deny-recordable"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreToolUse]
    }
    fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
        match &ctx.payload {
            HookPayload::PreToolUse { tool_name, .. } if tool_name == "recordable" => Ok(
                HookVerdict::Deny("recordable is off-limits in tests".into()),
            ),
            _ => Ok(HookVerdict::Allow),
        }
    }
    fn source(&self) -> HookSource {
        HookSource::Project
    }
}

/// A hook that observes (non-blocking) on PreToolUse + PostToolUse, never
/// blocks. The tool executes; the observations are recorded. Covers the
/// Allow/Observe keep-path through combine_verdicts + the full PostToolUse payload +
/// dispatch + record_hook_observations branches.
struct ObserveRecordableHook;
impl Hook for ObserveRecordableHook {
    fn name(&self) -> &str {
        "observe-recordable"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreToolUse, HookEvent::PostToolUse]
    }
    fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
        match &ctx.payload {
            HookPayload::PreToolUse { tool_name, .. }
            | HookPayload::PostToolUse { tool_name, .. }
                if tool_name == "recordable" =>
            {
                Ok(HookVerdict::Observe("recordable observed".into()))
            }
            _ => Ok(HookVerdict::Allow),
        }
    }
    fn source(&self) -> HookSource {
        HookSource::Project
    }
}

/// Build a runner whose first scripted response calls the recordable tool,
/// whose second is final text, and whose hook registry denies the recordable
/// tool on PreToolUse. Returns (runner, session, ran-counter).
fn deny_runner() -> (Runner, SessionId, Arc<AtomicU8>) {
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "recordable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(DenyRecordableHook));
    let runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    let session = SessionId::new();
    (runner, session, ran)
}

#[tokio::test]
async fn test_pre_tool_use_deny() {
    let (runner, session, ran) = deny_runner();
    let result = runner.run(session, "go".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        other => panic!("expected final output, got {other:?}"),
    };
    assert_eq!(text, "done");
    // The tool never executed: PreToolUse Deny removed it from the exec queue
    // + appended a blocked result before execute could run.
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "denied tool must not execute"
    );
    // The model saw the blocked result losslessly (carried by call_id).
    let blocked = runner
        .store()
        .trajectory_tail(session)
        .iter()
        .any(|ev| matches!(ev.event, SessionEvent::ToolResult { ref output, .. } if output.to_string().contains("blocked by hook")));
    assert!(
        blocked,
        "the denied tool_result carries the hook block reason"
    );
    // The result is a refusal, not a failed execution: the marker names the
    // hook as the source and the deny verdict as the reason.
    let output = runner
        .store()
        .trajectory_tail(session)
        .into_iter()
        .find_map(|entry| match entry.event {
            SessionEvent::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .expect("the denied call has a recorded result");
    assert!(tool_result_refused(&output), "{output} marks the refusal");
    assert_eq!(
        output.pointer("/refused/by").and_then(Value::as_str),
        Some("hook")
    );
    assert_eq!(
        output.pointer("/refused/verdict").and_then(Value::as_str),
        Some("policy"),
        "a deny verdict is recorded as a policy refusal"
    );
}

/// A call a hook refused is counted as refused and not as a failure: no
/// execution happened, and a failed count would report every policy block as
/// a broken tool.
#[tokio::test]
async fn test_denied_call_counts_refused() {
    let (runner, session, _ran) = deny_runner();
    runner.run(session, "go".into()).await.expect("run");
    let snapshot = runner.status_snapshot();
    assert_eq!(snapshot.tool_calls, 1);
    assert_eq!(snapshot.tool_success, 0);
    assert_eq!(snapshot.tool_errors, 0, "a denied call did not fail");
    assert_eq!(snapshot.tool_refused, 1);
}

#[tokio::test]
async fn test_hook_deny_records_signal() {
    // The Deny lands a durable HookSignal attributed to the hook (with its
    // name + reason) so the audit trail + ExPeL see WHO blocked WHAT + why —
    // not just the model-visible blocked result. The model sees the block
    // losslessly; the trajectory sees the verdict + the hook that issued it.
    let (runner, session, _ran) = deny_runner();
    runner.run(session, "go".into()).await.expect("run");
    let snap = runner.store().trajectory_tail(session);
    let signals: Vec<&SessionLogEntry> = snap
        .iter()
        .filter(|ev| matches!(ev.event, SessionEvent::HookSignal { .. }))
        .collect();
    let deny = signals.iter().find_map(|ev| match &ev.event {
        SessionEvent::HookSignal {
            verdict,
            hook_name,
            reason,
            tool_name,
            error,
            ..
        } if *verdict == HookVerdictKind::Deny => {
            Some((hook_name.clone(), reason.clone(), tool_name.clone(), *error))
        }
        _ => None,
    });
    let (hook_name, reason, tool_name, error) = deny.expect("a Deny HookSignal landed");
    assert_eq!(hook_name, "deny-recordable");
    assert!(
        reason.contains("off-limits"),
        "reason carries the hook's denial text, got: {reason}"
    );
    assert_eq!(tool_name.as_deref(), Some("recordable"));
    // A deliberate Deny is NOT a fault — error is None (the two are
    // orthogonal: verdict = effective result, error = cause).
    assert!(error.is_none(), "policy Deny must not set an error kind");
}

#[tokio::test]
async fn test_pre_tool_use_observe() {
    // An Observe verdict is non-blocking: the tool executes, PostToolUse
    // fires after, and the observation is recorded. Covers the Allow/Observe
    // keep-path + the full PostToolUse payload + dispatch + record branches.
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "recordable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(ObserveRecordableHook));
    let runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(_)));
    // Observe does not block: the tool executed once.
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "observe verdict must not block execution"
    );
    // The tool result landed in the trajectory (the run is lossless).
    let result_landed = runner
        .store()
        .trajectory_tail(session)
        .iter()
        .any(|ev| matches!(ev.event, SessionEvent::ToolResult { ref output, .. } if output.to_string().contains("ran")));
    assert!(result_landed, "the executed tool_result lands in the log");
}

#[tokio::test]
async fn test_no_registry_no_fire() {
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "recordable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let runner = runner_with(provider, tools);
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(_)));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "tool executes when no hook denies it"
    );
    assert!(
        !runner.hooks_registered(),
        "no registry wired on a plain runner"
    );
}

/// A hook that returns a Feedback verdict on PreToolUse for the recordable
/// tool. Feedback is non-terminal: the tool is blocked + the model sees the
/// self-correction signal, can retry with adjusted input.
struct FeedbackRecordableHook;
impl Hook for FeedbackRecordableHook {
    fn name(&self) -> &str {
        "feedback-recordable"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreToolUse]
    }
    fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
        match &ctx.payload {
            HookPayload::PreToolUse { tool_name, .. } if tool_name == "recordable" => {
                Ok(HookVerdict::Feedback("rewrite the recordable call".into()))
            }
            _ => Ok(HookVerdict::Allow),
        }
    }
    fn source(&self) -> HookSource {
        HookSource::Project
    }
}

/// A hook that escalates the recordable tool on PreToolUse: the call cannot
/// run before a human answers, so the pipeline blocks it and carries the
/// question to the model.
struct AskRecordableHook;
impl Hook for AskRecordableHook {
    fn name(&self) -> &str {
        "ask-recordable"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreToolUse]
    }
    fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
        match &ctx.payload {
            HookPayload::PreToolUse { tool_name, .. } if tool_name == "recordable" => {
                Ok(HookVerdict::Ask("allow this call?".into()))
            }
            _ => Ok(HookVerdict::Allow),
        }
    }
    fn source(&self) -> HookSource {
        HookSource::Project
    }
}

/// A tool that always fails execution, so PostToolUseFailure fires.
struct FailingTool;
impl Tool for FailingTool {
    fn name(&self) -> &str {
        "recordable"
    }
    fn description(&self) -> &str {
        "a tool that always errors"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async move { Err(ToolError::Failed("always fails".into())) })
    }
}

#[tokio::test]
async fn test_pre_tool_use_feedback() {
    // Feedback surfaces a self-correction signal: the tool is blocked + the
    // model sees the feedback reason, can retry with adjusted input. Covers
    // the Feedback arm + hook_feedback_json.
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "recordable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(FeedbackRecordableHook));
    let runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(_)));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "feedback blocks the call, tool does not execute"
    );
    let feedback = runner
        .store()
        .trajectory_tail(session)
        .iter()
        .any(|ev| matches!(ev.event, SessionEvent::ToolResult { ref output, .. } if output.to_string().contains("hook feedback")));
    assert!(
        feedback,
        "the feedback tool_result carries the self-correction signal"
    );
    // A feedback block is a refusal with its own verdict: it is neither an
    // execution failure nor a policy denial.
    let output = runner
        .store()
        .trajectory_tail(session)
        .into_iter()
        .find_map(|entry| match entry.event {
            SessionEvent::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .expect("the blocked call has a recorded result");
    assert!(tool_result_refused(&output), "{output} marks the refusal");
    assert_eq!(
        output.pointer("/refused/verdict").and_then(Value::as_str),
        Some("feedback")
    );
    assert_eq!(
        runner.status_snapshot().tool_refused,
        1,
        "the feedback block counts as a refusal"
    );
}

#[tokio::test]
async fn test_pre_tool_use_ask() {
    // An ask verdict escalates the call instead of answering it: the call
    // cannot run before a human responds, so it is refused with the question
    // attached for the model to read and answer.
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "recordable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(AskRecordableHook));
    let runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    let session = SessionId::new();
    runner.run(session, "go".into()).await.expect("run");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "an escalated call does not execute before an answer"
    );
    let output = runner
        .store()
        .trajectory_tail(session)
        .into_iter()
        .find_map(|entry| match entry.event {
            SessionEvent::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .expect("the escalated call has a recorded result");
    assert!(tool_result_refused(&output), "{output} marks the refusal");
    assert_eq!(
        output.pointer("/refused/by").and_then(Value::as_str),
        Some("hook")
    );
    assert_eq!(
        output.pointer("/refused/verdict").and_then(Value::as_str),
        Some("ask")
    );
    assert!(
        output
            .pointer("/error")
            .and_then(Value::as_str)
            .is_some_and(|text| text.contains("hook asks: allow this call?")),
        "the question reaches the model: {output}"
    );
}

#[tokio::test]
async fn test_post_tool_use_fires() {
    // A tool that errors: PostToolUseFailure fires with the error extracted
    // from the result. Covers the is_error=true payload-building branch.
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(FailingTool));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "recordable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(ObserveRecordableHook));
    let runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(_)));
    // The failing tool's error result landed in the trajectory.
    let failed = runner
        .store()
        .trajectory_tail(session)
        .iter()
        .any(|ev| matches!(ev.event, SessionEvent::ToolResult { ref output, .. } if output.to_string().contains("always fails")));
    assert!(failed, "the failing tool's error result lands losslessly");
}

/// Gap B idempotivity red line: a turn that crashed after the tool executed
/// (result in the durable log) but before the model reply landed. On redrive,
/// the tool must NOT re-execute — the model sees the existing ToolResult in
/// the log and regenerates the reply without re-requesting the tool. A
/// TurnAborted boundary marker lands before the regenerated content.
#[tokio::test]
async fn test_recover_turn_not_reexecute() {
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    // The provider scripts only the final text — on redrive the model sees
    // the partial turn (user input + tool call + tool result) in the log
    // and generates the reply, not a new tool call.
    let final_text = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider = Arc::new(FakeProvider::new(vec![final_text]));
    let runner = runner_with(provider, tools);
    let session = SessionId::new();

    // Manually append the partial turn: user input, tool call, tool result.
    // This simulates a crash after the tool executed but before the model
    // generated the reply.
    runner
        .append_user_input(session, "go".into())
        .await
        .expect("append user input");
    runner
        .store()
        .append(houyicoder_context::SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: "toolu_1".into(),
                tool: "recordable".into(),
                input: serde_json::json!({}),
            },
        })
        .await
        .expect("append tool call");
    runner
        .append_tool_result(
            session,
            "toolu_1".into(),
            "",
            serde_json::json!({"ran": true}),
            0,
        )
        .await
        .expect("append tool result");

    // The recording tool was NOT executed by us — we manually appended the
    // result. Counter is 0.
    assert_eq!(ran.load(Ordering::SeqCst), 0, "tool not yet executed");

    // Redrive: the model sees the partial turn + regenerates the reply.
    let result = runner.recover_turn(session).await.expect("redrive");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "redrive completes with a final output"
    );

    // Red line: the tool was NOT re-executed on redrive (counter still 0).
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "tool must NOT re-execute on redrive — its result is durable in the log"
    );

    // Guardrail 1: a TurnAborted boundary marker landed before the
    // regenerated content.
    let has_aborted = runner
        .store()
        .trajectory_tail(session)
        .iter()
        .any(|ev| matches!(ev.event, SessionEvent::TurnAborted { .. }));
    assert!(
        has_aborted,
        "TurnAborted boundary marker must land before the regenerated turn"
    );
}

/// Idempotivity for a crash during the assistant reply (partial
/// AssistantTextDelta landed but no authoritative AssistantMessage). On
/// recover, the model sees the partial turn and regenerates the full reply.
/// No tool is re-executed because the tool result is already durable.
#[tokio::test]
async fn test_recover_reply_not_reexecute() {
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    // The provider scripts the final text — on recover the model sees the
    // partial turn (user input + tool call + tool result; the streamed delta
    // is transport-only, not in the durable log) and generates the full reply.
    let final_text = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider = Arc::new(FakeProvider::new(vec![final_text]));
    let runner = runner_with(provider, tools);
    let session = SessionId::new();

    // Manually append a partial turn that crashed mid-reply: the tool
    // executed (result durable) and the model started streaming a reply
    // (one delta) but the process died before the authoritative message.
    runner
        .append_user_input(session, "go".into())
        .await
        .expect("append user input");
    runner
        .store()
        .append(houyicoder_context::SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: "toolu_1".into(),
                tool: "recordable".into(),
                input: serde_json::json!({}),
            },
        })
        .await
        .expect("append tool call");
    runner
        .append_tool_result(
            session,
            "toolu_1".into(),
            "",
            serde_json::json!({"ran": true}),
            0,
        )
        .await
        .expect("append tool result");
    runner
        .store()
        .append(houyicoder_context::SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::AssistantTextDelta { text: "par".into() },
        })
        .await
        .expect("append partial delta");

    assert_eq!(ran.load(Ordering::SeqCst), 0, "tool not yet executed");

    let result = runner.recover_turn(session).await.expect("recover");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "recover completes with a final output"
    );
    // Red line: tool NOT re-executed despite the partial reply crash.
    assert_eq!(
        ran.load(Ordering::SeqCst),
        0,
        "tool must NOT re-execute on recover after partial-reply crash"
    );
}

struct ViolationMemory {
    violations: Mutex<Vec<String>>,
}

impl MemoryProvider for ViolationMemory {
    fn write_in_scope(
        &self,
        _e: MemoryEntry,
        _scope: MemoryScope,
        _session_id: Option<&str>,
    ) -> Result<MemoryWriteOutcome, MemoryError> {
        Ok(MemoryWriteOutcome::Created)
    }
    fn record_gate_violation(&self, key: &str) {
        self.violations
            .lock()
            .expect("violations")
            .push(key.to_string());
    }
}

/// A PreToolUse Deny feeds signal B: the memory provider's
/// record_gate_violation counter accumulates for the denied rule. Closes
/// the U7 loop where a rule the agent keeps violating finally accumulates
/// enough violations for the dream to promote it into the project scope.
#[tokio::test]
async fn test_deny_records_gate_violation() {
    let memory = Arc::new(ViolationMemory {
        violations: Mutex::new(Vec::new()),
    });

    // A hook that denies the recordable tool with a reason that names the
    // rule (the memory key the dream would promote).
    struct DenyNamedRule;
    impl Hook for DenyNamedRule {
        fn name(&self) -> &str {
            "deny-test-placement"
        }
        fn events(&self) -> &[HookEvent] {
            &[HookEvent::PreToolUse]
        }
        fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
            match &ctx.payload {
                HookPayload::PreToolUse { tool_name, .. } if tool_name == "recordable" => {
                    Ok(HookVerdict::Deny("test-placement".into()))
                }
                _ => Ok(HookVerdict::Allow),
            }
        }
        fn source(&self) -> HookSource {
            HookSource::User
        }
    }

    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran.clone())));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "recordable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(DenyNamedRule));
    let mut runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    runner
        .memory
        .install_provider(Arc::clone(&memory) as Arc<dyn MemoryProvider>);
    let session = SessionId::new();
    let result = runner.run(session, "go".into()).await.expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(_)));
    // The deny fired exactly once, feeding signal B with the rule key.
    let violations = memory.violations.lock().expect("violations").clone();
    assert_eq!(violations.len(), 1, "exactly one deny -> one violation");
    assert_eq!(
        violations[0], "test-placement",
        "violation recorded against the deny reason (the rule key)"
    );
}

struct ProseDenyHook;
impl Hook for ProseDenyHook {
    fn name(&self) -> &str {
        "prose-deny"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreToolUse]
    }
    fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
        match &ctx.payload {
            HookPayload::PreToolUse { input, .. } if input["case"] == "prose" => Ok(
                HookVerdict::Deny("blocked bash edit of file.rs: use edit tool".into()),
            ),
            _ => Ok(HookVerdict::Allow),
        }
    }
    fn source(&self) -> HookSource {
        HookSource::User
    }
}

struct KeyedFeedbackHook;
impl Hook for KeyedFeedbackHook {
    fn name(&self) -> &str {
        "keyed-feedback"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PreToolUse]
    }
    fn rule_key(&self) -> Option<&str> {
        Some("prefer-edit-tool")
    }
    fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
        match &ctx.payload {
            HookPayload::PreToolUse { input, .. } if input["case"] == "keyed" => Ok(
                HookVerdict::Feedback("Use the structured edit tool instead.".into()),
            ),
            _ => Ok(HookVerdict::Allow),
        }
    }
    fn source(&self) -> HookSource {
        HookSource::User
    }
}

#[tokio::test]
async fn test_rule_key_skips_prose() {
    let memory = Arc::new(ViolationMemory {
        violations: Mutex::new(Vec::new()),
    });
    let ran = Arc::new(AtomicU8::new(0));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(RecordingTool::new(ran)));
    let first = CompletionResponse {
        output: vec![
            OutputItem::ToolCall {
                id: "c1".into(),
                name: "recordable".into(),
                input: serde_json::json!({"case": "prose"}),
            },
            OutputItem::ToolCall {
                id: "c2".into(),
                name: "recordable".into(),
                input: serde_json::json!({"case": "keyed"}),
            },
        ],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(ProseDenyHook));
    registry.register(Arc::new(KeyedFeedbackHook));
    let mut runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    runner
        .memory
        .install_provider(Arc::clone(&memory) as Arc<dyn MemoryProvider>);
    let result = runner
        .run(SessionId::new(), "go".into())
        .await
        .expect("run");
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(_)));
    let violations = memory.violations.lock().expect("violations").clone();
    assert_eq!(
        violations,
        vec!["prefer-edit-tool".to_string()],
        "free-text deny reason is skipped while structured rule_key on feedback is recorded"
    );
}

/// A tool whose output carries the private write-diff key, the way a file
/// edit reports its full-text change.
struct DiffTool;
impl Tool for DiffTool {
    fn name(&self) -> &str {
        "diffable"
    }
    fn description(&self) -> &str {
        "a tool that reports a file diff"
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
            Ok(serde_json::json!({
                "bytes": 4,
                "_diff": {
                    "path": "a.rs",
                    "old_text": "old body",
                    "new_text": "new body",
                },
            }))
        })
    }
}

/// A hook that captures the PostToolUse result output so a test can assert
/// which body the observers see.
struct CapturePostHook {
    seen: Arc<Mutex<Vec<String>>>,
}
impl Hook for CapturePostHook {
    fn name(&self) -> &str {
        "capture-post"
    }
    fn events(&self) -> &[HookEvent] {
        &[HookEvent::PostToolUse]
    }
    fn evaluate(&self, ctx: &HookContext) -> Result<HookVerdict, HookError> {
        if let HookPayload::PostToolUse { result, .. } = &ctx.payload {
            self.seen
                .lock()
                .expect("seen lock")
                .push(result.output.clone());
        }
        Ok(HookVerdict::Observe("captured".into()))
    }
    fn source(&self) -> HookSource {
        HookSource::Project
    }
}

/// The private diff key a write tool reports is lifted out before the
/// PostToolUse observer runs, so a hook never sees the raw full-file text,
/// while the durable result keeps the diff for a client to render.
#[tokio::test]
async fn test_hook_body_stripped() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(DiffTool));
    let first = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "call_1".into(),
            name: "diffable".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let second = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![first, second]));
    let registry = HookRegistry::new();
    registry.register(Arc::new(CapturePostHook { seen: seen.clone() }));
    let runner = runner_with(provider, tools).with_hooks(Arc::new(registry));
    let session = SessionId::new();
    runner.run(session, "go".into()).await.expect("run");

    let observed = seen.lock().expect("seen lock").clone();
    assert_eq!(observed.len(), 1, "PostToolUse fired once");
    assert!(
        !observed[0].contains("_diff"),
        "the hook body must not carry the private diff key, got: {}",
        observed[0]
    );
    assert!(
        !observed[0].contains("old body"),
        "the hook body must not carry the raw file text"
    );

    // The durable result still carries the diff for a client to render.
    let stored = runner
        .store()
        .trajectory_tail(session)
        .into_iter()
        .find_map(|entry| match entry.event {
            SessionEvent::ToolResult { diff, .. } => diff,
            _ => None,
        })
        .expect("the stored result keeps the diff");
    assert_eq!(stored.new_text, "new body");
}
