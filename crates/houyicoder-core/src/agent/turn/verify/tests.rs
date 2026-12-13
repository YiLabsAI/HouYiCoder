//! Tests for the verify gate's runner integration: a stub gate proves the runner
//! consults the gate on a final answer, replaces the output with a failure when
//! the gate errs, passes through when no gate is installed, and skips the gate
//! on an interruption.

use super::*;
use crate::agent::{RunOutcome, Runner, RunnerConfig, ToolRegistry};
use crate::provider::test_support::FakeProvider;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::llm::Usage;
use houyicoder_protocol::llm::{CompletionResponse, OutputItem};
use houyicoder_resilience::Retry;
use houyicoder_session::SessionStore;
use std::sync::Arc;

/// A test-only VerifyGate with a fixed result, so the runner's consultation of
/// the gate can be exercised without a real check. fail holds the outcome to
/// return.
struct StubVerifyGate {
    fail: Option<VerifyFailure>,
}
impl VerifyGate for StubVerifyGate {
    fn verify(
        &self,
        _session: SessionId,
        _store: &dyn SessionLog,
    ) -> PFut<'_, Result<(), VerifyFailure>> {
        let fail = self.fail.clone();
        Box::pin(async move {
            match fail {
                None => Ok(()),
                Some(f) => Err(f),
            }
        })
    }
}

fn runner_with(provider: Arc<dyn ModelProvider>) -> Runner {
    runner_with_tools(provider, ToolRegistry::new())
}

fn runner_with_tools(provider: Arc<dyn ModelProvider>, tools: ToolRegistry) -> Runner {
    Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))) as Arc<dyn SessionLog>,
        provider,
        tools,
        RunnerConfig {
            model: "test".into(),
            instructions: "you are a test agent".into(),
            max_turns: 5,
            max_output_tokens: 8_000,
            retry: Retry {
                max_attempts: 2,
                ..Retry::default()
            },
        },
    )
}

/// A tool that requires approval, exercising the Interruption path.
struct GuardedTool;
impl Tool for GuardedTool {
    fn name(&self) -> &str {
        "guarded"
    }
    fn description(&self) -> &str {
        "a tool that needs human approval"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        input: serde_json::Value,
    ) -> PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async move { Ok(serde_json::json!({"ran": input})) })
    }
    fn requires_approval(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn test_runner_gate_ok() {
    // Gate returns Ok so the run surfaces FinalOutput unchanged.
    let p = Arc::new(FakeProvider::text("done"));
    let gate = Arc::new(StubVerifyGate { fail: None });
    let runner = runner_with(p).with_verify_gate(gate);
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.unwrap();
    match result.outcome {
        RunOutcome::FinalOutput(t) => assert_eq!(t, "done"),
        other => panic!("expected final output, got {other:?}"),
    }
}

#[tokio::test]
async fn test_runner_gate_fail() {
    // Gate returns Err so FinalOutput is replaced with VerifyFailed
    // carrying the gate findings, so the caller can re-prompt the model.
    let p = Arc::new(FakeProvider::text("done"));
    let gate = Arc::new(StubVerifyGate {
        fail: Some(VerifyFailure {
            checks: vec!["clippy -D warnings: 2 errors".into()],
            suggestions: vec!["run cargo clippy --fix".into()],
        }),
    });
    let runner = runner_with(p).with_verify_gate(gate);
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.unwrap();
    match result.outcome {
        RunOutcome::VerifyFailed(f) => {
            assert!(f.checks.iter().any(|c| c.contains("clippy")));
            assert!(!f.suggestions.is_empty());
        }
        other => panic!("expected verify failed, got {other:?}"),
    }
}

#[tokio::test]
async fn test_runner_no_gate() {
    // No gate installed means FinalOutput passes through (backward compat).
    let p = Arc::new(FakeProvider::text("done"));
    let runner = runner_with(p);
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.unwrap();
    assert!(matches!(result.outcome, RunOutcome::FinalOutput(_)));
}

#[tokio::test]
async fn test_runner_gate_skips_interrupt() {
    // Verify only fires on FinalOutput, not Interruption — the caller must
    // resolve approvals first. A failing gate on an interrupted run would
    // wrongly shadow the approval flow.
    let resp = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "guarded".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let p = Arc::new(FakeProvider::new(vec![resp]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GuardedTool));
    let gate = Arc::new(StubVerifyGate {
        fail: Some(VerifyFailure {
            checks: vec!["should not run".into()],
            suggestions: vec![],
        }),
    });
    let runner = runner_with_tools(p, tools).with_verify_gate(gate);
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.unwrap();
    match result.outcome {
        RunOutcome::Interruption(a) => assert_eq!(a.len(), 1),
        other => panic!("expected interruption, got {other:?}"),
    }
}
