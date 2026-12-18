//! Overflow-path tests. Drive the provider ContextOverflow -> compress ->
//! bounded-retry chain. Route to a unique model id so enforced-limit writes
//! to the process-global learned-window store stay scoped here and never
//! reach sibling tests that resolve the default "test" window.

use super::*;
use crate::agent::cache_liveness::CACHE_TTL_MS;
use crate::agent::context::AssemblyInput;
use houyicoder_context::SessionEvent;
use houyicoder_protocol::llm::{
    CompletionResponse, ModelCapabilities, OutputItem, ProviderError, ToolDef,
};
use houyicoder_protocol::llm::{LlmEvent, Usage, UsageProvenance};
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
use std::process::id;

use super::compaction::CompactionSuppression;
use super::{GuardedTool, runner_with};
use futures::stream::iter;
use houyicoder_api::provider::stream_from_response;
use houyicoder_context::EventId;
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
