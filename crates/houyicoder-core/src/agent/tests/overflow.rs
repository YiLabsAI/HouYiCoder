//! Overflow-path tests. Drive the provider ContextOverflow -> compress ->
//! bounded-retry chain. Route to a unique model id so enforced-limit writes
//! to the process-global learned-window store stay scoped here and never
//! reach sibling tests that resolve the default "test" window.

use super::*;
use crate::agent::cache_liveness::CACHE_TTL_MS;
use crate::agent::context::AssemblyInput;
use houyicoder_context::SessionEvent;
use houyicoder_protocol::llm::{
    CompletionResponse, InputItem, ModelCapabilities, OutputItem, ProviderError, ToolDef,
};
use houyicoder_protocol::llm::{LlmEvent, Usage, UsageProvenance};
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
use std::process::id;

use super::compaction::CompactionSuppression;
use super::{GuardedTool, runner_with};
use crate::agent::ConversationSearchTool;
use crate::agent::model_window::record_learned_context_window;
use futures::stream::iter;
use houyicoder_api::provider::stream_from_response;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_context::{EventId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::cache_policy::PromptCacheFormat;
use houyicoder_protocol::llm::CompletionRequest;
use houyicoder_protocol::llm::ModelSettings;
use houyicoder_resilience::Retry;
use houyicoder_session::SessionStore;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::vec::IntoIter;

/// Build a runner on a unique model id so enforced-limit writes to the
/// global learned-window store do not leak into sibling tests resolving the
/// default "test" window.
fn runner_with_overflow(provider: Arc<dyn ModelProvider>, tools: ToolRegistry) -> Runner {
    let runner = runner_with(provider, tools);
    runner.set_model("stub-overflow-test".to_string());
    runner
}

fn overflow_err() -> ProviderError {
    // A real provider names the enforced window on a 413/overflow; the mock
    // reports 131072 so the bounded-error threading test can assert the
    // value surfaces on ContextOverflowBounded.
    ProviderError::ContextOverflow {
        enforced_limit: Some(131_072),
    }
}

/// A provider that returns ContextOverflow N times, then succeeds.
struct OverflowThenSucceedProvider {
    count: AtomicU32,
    overflow_times: u32,
    response: CompletionResponse,
    caps: ModelCapabilities,
}

impl OverflowThenSucceedProvider {
    fn new(overflow_times: u32, text: &str) -> Self {
        Self {
            count: AtomicU32::new(0),
            overflow_times,
            response: CompletionResponse {
                output: vec![OutputItem::Text {
                    text: text.to_string(),
                }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            },
            caps: ModelCapabilities::default(),
        }
    }
}

impl ModelProvider for OverflowThenSucceedProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        let resp = self.response.clone();
        Box::pin(async move { Ok(resp) })
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        let n = self.count.fetch_add(1, Ordering::SeqCst);
        if n < self.overflow_times {
            // Return ContextOverflow as the first (and only) stream event.
            Box::pin(iter(vec![Err(overflow_err())]))
        } else {
            stream_from_response(self.response.clone())
        }
    }
    fn capabilities(&self) -> ModelCapabilities {
        self.caps
    }
}

#[tokio::test]
async fn test_overflow_retries_then_compact() {
    // Provider returns ContextOverflow once, then succeeds. The overflow
    // handler compresses (folding the old events), retries, and the second
    // call succeeds -> FinalOutput (non-fatal).
    let p = Arc::new(OverflowThenSucceedProvider::new(1, "recovered"));
    let runner = runner_with_overflow(p, ToolRegistry::new());
    let session = SessionId::new();
    // Pre-populate with enough events that compress can fold something.
    for i in 0..6 {
        runner
            .store()
            .append(houyicoder_context::SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: if i == 0 {
                    SessionEvent::UserInput {
                        text: "do the work".into(),
                    }
                } else {
                    SessionEvent::AssistantMessage {
                        text: format!("response {i}"),
                        thinking: None,
                    }
                },
            })
            .await
            .unwrap();
    }
    let result = runner.run(session, "continue".into()).await.unwrap();
    match result.outcome {
        RunOutcome::FinalOutput(t) => assert_eq!(t, "recovered"),
        other => panic!("expected final output after overflow recovery, got {other:?}"),
    }
    // Verify a checkpoint was persisted (compress ran).
    let snap = runner.store().current_view(session).await.unwrap();
    assert!(
        snap.last_checkpoint.is_some(),
        "compress persisted a checkpoint"
    );
}

#[tokio::test]
async fn test_overflow_no_progress_fails() {
    // Provider returns ContextOverflow, but the session has only 1 assistant
    // turn (fewer than tail_turns=4) -> compress makes no progress (all
    // Verbatim) -> fail-closed with ContextOverflowNoProgress.
    let p = Arc::new(OverflowThenSucceedProvider::new(10, "never"));
    let runner = runner_with_overflow(p, ToolRegistry::new());
    let session = SessionId::new();
    // Only 1 assistant turn — compress cannot fold anything.
    runner
        .store()
        .append(houyicoder_context::SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "do work".into(),
            },
        })
        .await
        .unwrap();
    runner
        .store()
        .append(houyicoder_context::SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: "ok".into(),
                thinking: None,
            },
        })
        .await
        .unwrap();
    let err = runner.run(session, "continue".into()).await.unwrap_err();
    assert!(
        matches!(err, RunError::ContextOverflowNoProgress),
        "expected no-progress fail-closed, got {err:?}"
    );
    // A NoProgress (all-Verbatim + still over ceiling) sets a Sticky
    // suppress so the next turn does not retry the doomed compact. This
    // pins the suppress state on the NoProgress path, which the test
    // previously left unasserted (it only checked the error variant).
    assert_eq!(
        runner.compaction_suppression(),
        CompactionSuppression::Sticky,
        "NoProgress should set Sticky suppress so auto-compact does not retry pointlessly next turn"
    );
}

#[tokio::test]
async fn test_overflow_still_overflows_bounded() {
    // Provider always returns ContextOverflow. Compress runs (folds events),
    // but the next call still overflows. After 2 retries -> fail-closed
    // bounded (no infinite retry avalanche).
    let p = Arc::new(OverflowThenSucceedProvider::new(100, "never"));
    let runner = runner_with_overflow(p, ToolRegistry::new());
    let session = SessionId::new();
    // Pre-populate with enough events that compress can fold.
    for i in 0..6 {
        runner
            .store()
            .append(houyicoder_context::SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: if i == 0 {
                    SessionEvent::UserInput {
                        text: "do the work".into(),
                    }
                } else {
                    SessionEvent::AssistantMessage {
                        text: format!("response {i}"),
                        thinking: None,
                    }
                },
            })
            .await
            .unwrap();
    }
    let err = runner.run(session, "continue".into()).await.unwrap_err();
    // The Display string must carry the real limit so a caller that surfaces
    // the message tells the user the provider's enforced window, not just the
    // retry count. Captured before the match moves err.
    let msg = err.to_string();
    match err {
        RunError::ContextOverflowBounded {
            retries,
            enforced_limit,
        } => {
            assert_eq!(retries, 2, "must exhaust 2 retries before fail-closed");
            // The provider named 131072 on its ContextOverflow; that value
            // must thread through to the error so the caller can surface the
            // real limit to the user. A regression that drops the field
            // would leave this None.
            assert_eq!(
                enforced_limit,
                Some(131_072),
                "enforced_limit must surface from the provider overflow"
            );
            assert!(
                msg.contains("131072") && msg.contains("provider enforces"),
                "display must name the enforced limit: {msg}"
            );
        }
        other => panic!("expected bounded overflow, got {other:?}"),
    }
}

/// A provider that always overflows routes through the abortable compress
/// select (the Some arm), not a bare await. With an empty store compress
/// makes no progress -> ContextOverflowNoProgress. Pins the compress await
/// is wrapped in the token select so a stall there is Esc-reachable.
struct OverflowProvider;
impl ModelProvider for OverflowProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async { Err(overflow_err()) })
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        Box::pin(iter(vec![Err(overflow_err())]))
    }
}

#[tokio::test]
async fn test_overflow_compress_abortable() {
    let p = Arc::new(OverflowProvider);
    let runner = runner_with_overflow(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await;
    assert!(
        matches!(
            result,
            Err(RunError::ContextOverflowNoProgress | RunError::ContextOverflowBounded { .. })
        ),
        "overflow->compress->no progress: {result:?}"
    );
}

#[tokio::test]
async fn test_overflow_provider_complete() {
    // The run path uses stream, not complete; exercise complete directly so
    // the mock's overflow-error surface is covered (it is the same error
    // shape stream returns).
    let p = OverflowProvider;
    let err = p
        .complete(CompletionRequest {
            model: "test".into(),
            instructions: String::new(),
            dynamic_boundary: None,
            input: vec![],
            tools: vec![],
            settings: ModelSettings::default(),
            cache_breakpoints: Vec::new(),
            cache_format: PromptCacheFormat::AutoPrefix,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::ContextOverflow { .. }));
}

#[test]
fn test_overflow_display_no_limit() {
    // The pre-flight path (assembled context exceeded the threshold before a
    // request was sent) carries enforced_limit = None. Its Display must not
    // claim a provider-enforced limit it does not have.
    let err = RunError::ContextOverflowBounded {
        retries: 2,
        enforced_limit: None,
    };
    let msg = err.to_string();
    assert!(msg.contains("fail-closed"), "displays fail-closed: {msg}");
    assert!(
        !msg.contains("provider enforces"),
        "none-limit must not claim a provider limit: {msg}"
    );
}

#[tokio::test]
async fn test_cache_break_compact_attribution() {
    // A turn with high cache_read, then a compact flag, then a turn with
    // low cache_read: the sharp drop is detected + attributed to compact.
    let runner = runner_with_overflow(
        Arc::new(OverflowThenSucceedProvider::new(0, "x")),
        ToolRegistry::new(),
    );
    let session = SessionId::new();
    let high = Usage {
        cache_read_input_tokens: 5000,
        input_tokens: 5000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    // Simulate a compact since the previous response.
    runner.cache_compact_flag.store(true, Ordering::Relaxed);
    // Next turn: cache_read dropped to 0 (the compact rewrote the prefix).
    let zero = Usage {
        input_tokens: 5000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &zero, false, None)
        .await
        .unwrap();
    let events = runner.store().replay(session).await.unwrap();
    let break_events: Vec<_> = events
        .iter()
        .filter(|e| {
            matches!(
                &e.event,
                SessionEvent::CacheBreak { cause, .. } if cause == "compact"
            )
        })
        .collect();
    assert_eq!(
        break_events.len(),
        1,
        "one CacheBreak attributed to compact"
    );
}

#[tokio::test]
async fn test_cache_break_model_switch() {
    // Same drop but the model-switch flag is set instead of compact.
    let runner = runner_with_overflow(
        Arc::new(OverflowThenSucceedProvider::new(0, "x")),
        ToolRegistry::new(),
    );
    let session = SessionId::new();
    let high = Usage {
        cache_read_input_tokens: 8000,
        input_tokens: 8000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    runner
        .cache_model_switch_flag
        .store(true, Ordering::Relaxed);
    let zero = Usage {
        input_tokens: 8000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &zero, false, None)
        .await
        .unwrap();
    let events = runner.store().replay(session).await.unwrap();
    assert!(
        events.iter().any(|e| {
            matches!(
                &e.event,
                SessionEvent::CacheBreak { cause, .. } if cause == "model-switch"
            )
        }),
        "break attributed to model-switch"
    );
}

#[tokio::test]
async fn test_cache_break_no_drop() {
    // When cache_read does not drop, no CacheBreak event is recorded.
    let runner = runner_with_overflow(
        Arc::new(OverflowThenSucceedProvider::new(0, "x")),
        ToolRegistry::new(),
    );
    let session = SessionId::new();
    let high = Usage {
        cache_read_input_tokens: 5000,
        input_tokens: 5000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    // Second turn: same cache_read — no drop, no break.
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    let events = runner.store().replay(session).await.unwrap();
    assert!(
        events
            .iter()
            .all(|e| !matches!(&e.event, SessionEvent::CacheBreak { .. })),
        "no CacheBreak when cache_read does not drop"
    );
}

#[tokio::test]
async fn test_cache_break_unknown() {
    // A sharp drop with neither the compact nor the model-switch flag set is
    // attributed to "unknown" — the break is real but its cause is not.
    let runner = runner_with_overflow(
        Arc::new(OverflowThenSucceedProvider::new(0, "x")),
        ToolRegistry::new(),
    );
    let session = SessionId::new();
    let high = Usage {
        cache_read_input_tokens: 8000,
        input_tokens: 8000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    // Next turn: cache_read dropped to 0, no flag set since the last response.
    let zero = Usage {
        input_tokens: 8000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &zero, false, None)
        .await
        .unwrap();
    let events = runner.store().replay(session).await.unwrap();
    assert!(
        events.iter().any(|e| {
            matches!(
                &e.event,
                SessionEvent::CacheBreak { cause, .. } if cause == "unknown"
            )
        }),
        "drop with no flag attributes to unknown"
    );
}

// A scripted stream item: either hand back a completion response, or emit a
// ContextOverflow as the first stream event. Used to drive interaction
// sequences where the overflow lands on a specific turn (a resume boundary, a
// model-switch boundary) rather than every call.
enum FakeStreamItem {
    Response(CompletionResponse),
    Overflow,
}

/// A fake provider that plays a programmed sequence of stream items, each
/// either a completion response or a ContextOverflow error. Like
/// FakeProvider for the response-only case; the overflow arm lets a test
/// place an overflow on a precise turn (e.g. the resumed turn after an
/// interrupted tool call) instead of on every call.
struct FakeStreamProvider {
    items: Mutex<IntoIter<FakeStreamItem>>,
    last: Mutex<Option<CompletionResponse>>,
}

impl FakeStreamProvider {
    fn new(items: Vec<FakeStreamItem>) -> Self {
        Self {
            items: Mutex::new(items.into_iter()),
            last: Mutex::new(None),
        }
    }
}

impl ModelProvider for FakeStreamProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        let resp = self
            .last
            .lock()
            .expect("last mutex")
            .clone()
            .unwrap_or_else(|| CompletionResponse {
                output: vec![],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            });
        Box::pin(async move { Ok(resp) })
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        let next = self.items.lock().expect("script mutex").next();
        match next {
            Some(FakeStreamItem::Response(r)) => {
                *self.last.lock().expect("last mutex") = Some(r.clone());
                stream_from_response(r)
            }
            Some(FakeStreamItem::Overflow) => Box::pin(iter(vec![Err(overflow_err())])),
            None => {
                let last = self
                    .last
                    .lock()
                    .expect("last mutex")
                    .clone()
                    .expect("script exhausted with no prior response");
                stream_from_response(last)
            }
        }
    }
}

/// Build a runner on a unique model id with a custom max_turns, so the
/// resume-then-overflow path does not trip the default max_turns=5 cap when
/// pre-populated assistant events inflate the cumulative turn count.
fn runner_overflow_maxturn(
    provider: Arc<dyn ModelProvider>,
    tools: ToolRegistry,
    max_turns: u32,
) -> Runner {
    Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        provider,
        tools,
        RunnerConfig {
            model: "stub-overflow-test".into(),
            instructions: "you are a test agent".into(),
            max_turns,
            max_output_tokens: 8_000,
            retry: Retry {
                max_attempts: 2,
                ..Retry::default()
            },
        },
    )
}

#[tokio::test]
async fn test_resume_then_overflow_recovers() {
    // resume after an interrupted tool call. The resumed turn
    // re-enters drive_loop, whose pre-flight and provider-call path is the
    // same as run's. A provider overflow on the resumed turn must trigger
    // compress and retry (the context never bricks), not a hard fail-closed.
    // Script: tool-call (interruption) -> overflow -> recovered text.
    let p = Arc::new(FakeStreamProvider::new(vec![
        FakeStreamItem::Response(CompletionResponse {
            output: vec![OutputItem::ToolCall {
                id: "c1".into(),
                name: "guarded".into(),
                input: serde_json::json!({}),
            }],
            usage: Usage::default(),
            model: "stub-overflow-test".into(),
            finish_reason: None,
        }),
        FakeStreamItem::Overflow,
        FakeStreamItem::Response(CompletionResponse {
            output: vec![OutputItem::Text {
                text: "recovered".into(),
            }],
            usage: Usage::default(),
            model: "stub-overflow-test".into(),
            finish_reason: None,
        }),
    ]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GuardedTool::new()));
    // max_turns above the cumulative count (pre-populated assistants + the
    // run's tool-call turn + the resumed turn) so the cap does not mask the
    // overflow-recovery path.
    let runner = runner_overflow_maxturn(p, tools, 20);
    let session = SessionId::new();
    // Pre-populate enough assistant events that compress can fold (>=
    // tail_turns); an empty store would make compress no-progress and
    // fail-closed here.
    for i in 0..6 {
        runner
            .store()
            .append(houyicoder_context::SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: if i == 0 {
                    SessionEvent::UserInput {
                        text: "do the work".into(),
                    }
                } else {
                    SessionEvent::AssistantMessage {
                        text: format!("response {i}"),
                        thinking: None,
                    }
                },
            })
            .await
            .unwrap();
    }
    // Run 1: the guarded tool call is pending approval -> Interruption.
    let r1 = runner.run(session, "continue".into()).await.unwrap();
    match r1.outcome {
        RunOutcome::Interruption(pending) => {
            assert_eq!(pending.len(), 1, "one pending guarded call");
            assert_eq!(pending[0].call_id, "c1");
        }
        other => panic!("run 1 should interrupt for approval: {other:?}"),
    }
    // Resume: approve c1 -> the loop continues -> provider overflows -> compress
    // folds the pre-populated tail -> retry -> recovered text. Not a brick.
    let r2 = runner
        .resume(session, &[ApprovalDecision::approve("c1")])
        .await
        .unwrap();
    let t = match r2.outcome {
        RunOutcome::FinalOutput(t) => t,
        other => panic!("resume should recover to final output: {other:?}"),
    };
    assert_eq!(t, "recovered");
    let snap = runner.store().current_view(session).await.unwrap();
    assert!(
        snap.last_checkpoint.is_some(),
        "compress ran during resume-overflow recovery"
    );
}

#[tokio::test]
async fn test_fake_stream_complete() {
    // The run path uses stream, not complete; exercise complete directly so
    // the fallback-when-no-prior-response branch is covered. With no prior
    // stream call, complete returns the empty default.
    let p = FakeStreamProvider::new(vec![]);
    let resp = p
        .complete(CompletionRequest {
            model: "test".into(),
            instructions: String::new(),
            dynamic_boundary: None,
            input: vec![],
            tools: vec![],
            settings: ModelSettings::default(),
            cache_breakpoints: Vec::new(),
            cache_format: PromptCacheFormat::AutoPrefix,
        })
        .await
        .unwrap();
    assert!(resp.output.is_empty(), "no prior response -> empty default");
}

/// A break caused by the prefix itself names which half moved. The prefix is
/// two independent halves — the system prompt and the tool schemas — and a
/// reader chasing a cache miss needs to know which one to look at.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one four-turn attribution journey; the runner and temp dirs are the fixture"
)]
async fn test_break_names_prefix_half() {
    let runner = runner_with_overflow(
        Arc::new(OverflowThenSucceedProvider::new(0, "x")),
        ToolRegistry::new(),
    );
    let session = SessionId::new();
    let mut root = temp_dir();
    root.push(format!("cache-half-{}", id()));
    let a = root.join("a");
    let b = root.join("b");
    create_dir_all(&a).expect("mkdir a");
    create_dir_all(&b).expect("mkdir b");
    write(a.join("AGENTS.md"), "# Rules A\n\nrules a.").expect("write a");
    write(b.join("AGENTS.md"), "# Rules B\n\nrules b.").expect("write b");
    let prov = UsageProvenance {
        input_reported: true,
        cache_read_reported: true,
        ..UsageProvenance::default()
    };
    let high = Usage {
        cache_read_input_tokens: 8000,
        input_tokens: 8000,
        provenance: prov,
        ..Usage::default()
    };
    let zero = Usage {
        input_tokens: 8000,
        provenance: prov,
        ..Usage::default()
    };
    let build_tools = |tools: &[ToolDef]| {
        runner.context_builder.build_for_turn(
            &[],
            None,
            None,
            &AssemblyInput {
                tool_defs: tools,
                active_rules: None,
                memory_index: None,
                announced_skills: &[],
                discovered_skills: &[],
                mcp_instructions: None,
            },
            false,
        );
    };

    // First turn against prefix A.
    runner.context_builder.switch_cwd(a.clone());
    runner.context_builder.reset_frozen_prompt();
    build_tools(&[]);
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();

    // Second turn: the system prompt half changed, the tools half did not.
    runner.context_builder.switch_cwd(b.clone());
    runner.context_builder.reset_frozen_prompt();
    build_tools(&[]);
    runner
        .append_turn_usage(session, "test", &zero, false, None)
        .await
        .unwrap();

    // Third turn: restore high cache, then change tool definitions only.
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    let tool = ToolDef {
        name: "extra_tool".into(),
        description: "desc".into(),
        input_schema: serde_json::json!({"type": "object"}),
    };
    build_tools(&[tool]);
    runner
        .append_turn_usage(session, "test", &zero, false, None)
        .await
        .unwrap();

    // Fourth turn: restore high cache with identical prefix, then age the
    // previous timestamp past the provider TTL window.
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    if let Ok(mut slot) = runner.cache_prev_prefix.lock()
        && let Some((_, ts)) = slot.as_mut()
    {
        *ts = ts.saturating_sub(CACHE_TTL_MS + 1_000);
    }
    runner
        .append_turn_usage(session, "test", &zero, false, None)
        .await
        .unwrap();

    let events = runner.store().replay(session).await.unwrap();
    let causes: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.event {
            SessionEvent::CacheBreak { cause, .. } => Some(cause.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        causes,
        vec![
            "system-project-context-changed".to_string(),
            "tools-changed".to_string(),
            "ttl-expired".to_string(),
        ],
        "each prefix or TTL break is attributed to its specific cause"
    );
    remove_dir_all(&root).ok();
}

#[tokio::test]
async fn test_cache_break_retention_demoted() {
    let runner = runner_with_overflow(
        Arc::new(OverflowThenSucceedProvider::new(0, "x")),
        ToolRegistry::new(),
    );
    let session = SessionId::new();
    let high = Usage {
        cache_read_input_tokens: 8_000,
        input_tokens: 8_000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &high, false, None)
        .await
        .unwrap();
    runner.cached_prefix().mark_retention_demoted();
    let zero = Usage {
        input_tokens: 8_000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "test", &zero, false, None)
        .await
        .unwrap();
    let events = runner.store().replay(session).await.unwrap();
    assert!(
        events.iter().any(|event| matches!(
            &event.event,
            SessionEvent::CacheBreak { cause, .. } if cause == "retention-demoted"
        )),
        "a retention demotion is named instead of unknown"
    );
}

/// A conservative token estimate over a request body, matching the
/// tokenizer's large-text path closely enough for a provider limit stub.
fn estimate_request_tokens(req: &CompletionRequest) -> usize {
    let mut bytes = req.instructions.len();
    for item in &req.input {
        match item {
            InputItem::User { content } => bytes += content.len(),
            InputItem::Assistant {
                content,
                reasoning,
                tool_calls,
            } => {
                bytes += content.len();
                if let Some(reasoning) = reasoning {
                    bytes += reasoning.len();
                }
                for call in tool_calls {
                    bytes += call.name.len() + call.input.to_string().len();
                }
            }
            InputItem::ToolResult { output, .. } => bytes += output.to_string().len(),
        }
    }
    bytes / 4
}

const UNNUMBERED_LIMIT_TOKENS: usize = 128_000;

/// A provider that rejects requests over a fixed token count without naming
/// that limit, so the runner must infer it from the rejected request.
struct UnnumberedOverflowProvider {
    rejects: AtomicU32,
    responses: AtomicU32,
    response: CompletionResponse,
}

impl UnnumberedOverflowProvider {
    fn new(text: &str) -> Self {
        Self {
            rejects: AtomicU32::new(0),
            responses: AtomicU32::new(0),
            response: CompletionResponse {
                output: vec![OutputItem::Text {
                    text: text.to_string(),
                }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            },
        }
    }
}

impl ModelProvider for UnnumberedOverflowProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        let over = estimate_request_tokens(&req) > UNNUMBERED_LIMIT_TOKENS;
        let response = self.response.clone();
        Box::pin(async move {
            if over {
                return Err(ProviderError::ContextOverflow {
                    enforced_limit: None,
                });
            }
            Ok(response)
        })
    }
    fn stream(
        &self,
        req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        if estimate_request_tokens(&req) > UNNUMBERED_LIMIT_TOKENS {
            self.rejects.fetch_add(1, Ordering::SeqCst);
            Box::pin(iter(vec![Err(ProviderError::ContextOverflow {
                enforced_limit: None,
            })]))
        } else {
            self.responses.fetch_add(1, Ordering::SeqCst);
            stream_from_response(self.response.clone())
        }
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// The folded user-input preview in one recorded request, if present.
fn folded_user_preview(req: &CompletionRequest) -> Option<String> {
    req.input.iter().find_map(|item| match item {
        InputItem::User { content } if content.contains("folded user input") => {
            Some(content.clone())
        }
        _ => None,
    })
}

/// The event id a folded preview names for its recall handle.
fn preview_event_id(folded: &str) -> String {
    folded
        .split("event_id ")
        .nth(1)
        .expect("preview names the event id")
        .split(|c: char| c == ']' || c.is_whitespace())
        .next()
        .expect("event id token")
        .to_string()
}

/// Every user-role item in a recorded request joined for inspection.
fn request_user_text(req: &CompletionRequest) -> String {
    req.input
        .iter()
        .filter_map(|item| match item {
            InputItem::User { content } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A provider that records every request it accepts and answers with text.
struct RequestRecordingProvider {
    requests: Mutex<Vec<CompletionRequest>>,
    response: CompletionResponse,
}

impl RequestRecordingProvider {
    fn new(text: &str) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            response: CompletionResponse {
                output: vec![OutputItem::Text {
                    text: text.to_string(),
                }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            },
        }
    }
}

impl ModelProvider for RequestRecordingProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        let response = self.response.clone();
        Box::pin(async move { Ok(response) })
    }
    fn stream(
        &self,
        req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        self.requests.lock().expect("requests lock").push(req);
        stream_from_response(self.response.clone())
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A provider limit without a numeric limit is learned from the rejected
/// request, so only the first of three rounds is rejected and then the
/// conversation converges under the inferred window.
#[tokio::test]
async fn test_unnumbered_overflow_learns() {
    let provider = Arc::new(UnnumberedOverflowProvider::new("ok"));
    let runner = runner_with_overflow(provider.clone(), ToolRegistry::new());
    runner.set_model("stub-overflow-learn-test".to_string());
    let session = SessionId::new();
    runner
        .store()
        .append(houyicoder_context::SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "seed the session".into(),
            },
        })
        .await
        .unwrap();
    for round in 0..8 {
        runner
            .store()
            .append(houyicoder_context::SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: SessionEvent::AssistantMessage {
                    text: format!("round {round} {}", "x".repeat(70_000)),
                    thinking: None,
                },
            })
            .await
            .unwrap();
    }
    for round in 0..3 {
        let result = runner
            .run(session, format!("round {round}"))
            .await
            .expect("the learned window recovers the turn");
        match result.outcome {
            RunOutcome::FinalOutput(text) => assert_eq!(text, "ok"),
            other => panic!("expected final output, got {other:?}"),
        }
    }
    assert_eq!(
        provider.rejects.load(Ordering::SeqCst),
        1,
        "only the first over-limit request is rejected"
    );
    assert_eq!(
        provider.responses.load(Ordering::SeqCst),
        3,
        "each of the three rounds ends with one accepted response"
    );
    let learned = runner.snapshot_inference().context_window;
    assert!(
        learned > 130_000 && learned < 150_000,
        "the unnumbered overflow learns nine tenths of the rejected input: {learned}"
    );
}

/// A single oversized user input is folded in place, reaching the model as a
/// head-and-tail preview with an event id that pages the full text back, and
/// the next turn resumes from the same compact prefix.
#[tokio::test]
async fn test_oversized_input_folds() {
    let provider = Arc::new(RequestRecordingProvider::new("ok"));
    let runner = runner_with_overflow(provider.clone(), ToolRegistry::new());
    runner.set_model("stub-overflow-fold-test".to_string());
    let session = SessionId::new();
    let mut giant = String::with_capacity(1_200_100);
    giant.push_str("HEAD_MARKER\n");
    giant.push_str(&"a".repeat(600_000));
    let middle_offset = giant.chars().count();
    giant.push_str("MIDDLE_MARKER\n");
    giant.push_str(&"b".repeat(590_000));
    giant.push_str("TAIL_MARKER");
    let giant_chars = giant.chars().count();
    let result = runner
        .run(session, giant.clone())
        .await
        .expect("an oversized input must not fail the turn");
    match result.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "ok"),
        other => panic!("expected final output, got {other:?}"),
    }
    let folded = {
        let requests = provider.requests.lock().expect("requests lock");
        assert_eq!(
            requests.len(),
            1,
            "the folded request reaches the model once"
        );
        folded_user_preview(&requests[0]).expect("the model receives the folded user input")
    };
    assert!(folded.contains("HEAD_MARKER"), "opening preview: {folded}");
    assert!(folded.contains("TAIL_MARKER"), "closing preview: {folded}");
    assert!(
        !folded.contains("MIDDLE_MARKER"),
        "body is folded: {folded}"
    );
    assert!(folded.len() < 2_000, "the preview is compact");
    let event_id = preview_event_id(&folded);
    let events = runner.store().replay(session).await.unwrap();
    assert!(
        events.iter().any(|entry| {
            matches!(&entry.event, SessionEvent::PayloadFolds { folds, .. } if folds.iter().any(|row| row.block_ref == format!("user:{event_id}") && row.decision == "fold"))
        }),
        "the fold decision is persisted in the log"
    );
    assert!(
        events.iter().any(|entry| {
            matches!(&entry.event, SessionEvent::UserInput { text } if text.len() == giant.len())
        }),
        "the full user input stays immutable in the log"
    );
    let meter = Arc::new(AtomicU32::new(0));
    let tool = ConversationSearchTool::new(runner.store(), meter.clone());
    let ctx = ToolCtx::new("recall_1").with_session(session);
    let page = tool
        .execute(
            ctx,
            serde_json::json!({"event_id": event_id, "offset": middle_offset, "len": 200}),
        )
        .await
        .expect("conversation_search pages the folded input by event id");
    assert_eq!(page["result"]["offset"], middle_offset);
    assert_eq!(page["result"]["total"], giant_chars);
    assert!(
        page["result"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("MIDDLE_MARKER")),
        "the middle is readable through the event id: {page}"
    );
    assert_eq!(
        meter.load(Ordering::Relaxed),
        1,
        "reading a folded input counts as a recall"
    );
    let follow = runner
        .run(session, "follow up".into())
        .await
        .expect("the next turn continues");
    match follow.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "ok"),
        other => panic!("expected final output, got {other:?}"),
    }
    let requests = provider.requests.lock().expect("requests lock");
    assert_eq!(requests.len(), 2, "the follow-up sends one new request");
    let follow_text = request_user_text(&requests[1]);
    assert!(
        follow_text.contains("folded user input") && follow_text.contains(event_id.as_str()),
        "the next turn reuses the compact folded prefix: {follow_text}"
    );
    assert!(
        !follow_text.contains("MIDDLE_MARKER"),
        "the next turn never resends the full input"
    );
}

async fn seed_cas_tool_results(runner: &Runner, session: SessionId, blocks: usize) {
    runner
        .store()
        .append(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "seed the session".into(),
            },
        })
        .await
        .unwrap();
    let payload = "0123456789abcdefghij".repeat(1_500);
    let stored = serde_json::to_vec(&serde_json::json!(payload)).unwrap();
    let hash = runner
        .store()
        .backend()
        .block_put(stored)
        .await
        .expect("store the block");
    for index in 0..blocks {
        let call_id = format!("cas-{index}");
        runner
            .store()
            .append(SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: SessionEvent::ToolCall {
                    call_id: call_id.clone(),
                    tool: "read".into(),
                    input: serde_json::json!({"path": format!("file{index}.rs")}),
                },
            })
            .await
            .unwrap();
        runner
            .store()
            .append(SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: SessionEvent::ToolResult {
                    call_id,
                    output: serde_json::json!({
                        "data": {
                            "block_ref": hash.0,
                            "preview": "file preview"
                        }
                    }),
                    duration_ms: 1,
                    started_at_ms: None,
                    diff: None,
                },
            })
            .await
            .unwrap();
    }
}

fn summarized_block_count(input: &[InputItem]) -> usize {
    input
        .iter()
        .filter(|item| match item {
            InputItem::ToolResult { output, .. } => output
                .get("data")
                .is_some_and(|data| data["summarized"] == true),
            _ => false,
        })
        .count()
}

#[tokio::test]
async fn test_overflow_demotes_blocks() {
    let provider = Arc::new(RequestRecordingProvider::new("ok"));
    let model = "stub-overflow-cas-test";
    record_learned_context_window(model, Some(40_000));
    let runner = runner_with_overflow(provider.clone(), ToolRegistry::new());
    runner.set_model(model.to_string());
    let session = SessionId::new();
    seed_cas_tool_results(&runner, session, 4).await;
    let result = runner
        .run(session, "recover with summaries".into())
        .await
        .expect("CAS-only tail recovers by demoting materialized blocks");
    match result.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "ok"),
        other => panic!("expected final output, got {other:?}"),
    }
    {
        let requests = provider.requests.lock().expect("requests lock");
        assert_eq!(
            requests.len(),
            1,
            "the rebuilt request reaches the model once"
        );
        assert_eq!(
            summarized_block_count(&requests[0].input),
            4,
            "the materialized CAS blocks are served as summaries"
        );
    }
    let decisions = runner.cached_prefix().decision_snapshot();
    assert!(!decisions.is_empty(), "the first turn records decisions");
    assert!(
        decisions.iter().all(|row| row.decision != "materialize"),
        "the recorded decisions are lowered"
    );
    let compacted = runner
        .compress(session)
        .await
        .expect("no-progress compaction runs");
    assert!(!compacted, "the verbatim tail has nothing to fold");
    assert_eq!(
        runner.cached_prefix().decision_snapshot(),
        decisions,
        "no-progress compaction keeps the held decisions"
    );
    let result = runner
        .run(session, "continue after compaction".into())
        .await
        .expect("the next turn still frames the CAS blocks as summaries");
    match result.outcome {
        RunOutcome::FinalOutput(text) => assert_eq!(text, "ok"),
        other => panic!("expected final output, got {other:?}"),
    }
    let requests = provider.requests.lock().expect("requests lock");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        summarized_block_count(&requests[1].input),
        4,
        "the lowered tier survives a no-progress compaction"
    );
}
