//! Tests for this module.

use super::*;
use crate::provider::test_support::FakeProvider;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::provider::stream_from_response;
use houyicoder_async::PStream;
use houyicoder_context::{EventId, SessionId};
use houyicoder_protocol::llm::{EffortLevel, ProviderError, Usage};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

fn ev(session: SessionId, id: EventId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id,
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

fn user(text: &str) -> SessionEvent {
    SessionEvent::UserInput { text: text.into() }
}

fn assistant(text: &str) -> SessionEvent {
    SessionEvent::AssistantMessage {
        text: text.into(),
        thinking: None,
    }
}

/// An Unknown kind (a future-binary event type the current binary does not
/// recognize) carries no byte length — it budgets as zero so the batch
/// estimator does not choke on a forward-compatible event.
#[test]
fn test_byte_len_unknown_zero() {
    let e = ev(SessionId::new(), EventId::new(), SessionEvent::Unknown);
    assert_eq!(event_byte_len(&e), 0);
}

#[test]
fn test_summarizer_instruction_has_sections() {
    assert!(
        SUMMARIZER_INSTRUCTION.contains("Primary intent"),
        "{SUMMARIZER_INSTRUCTION}"
    );
    assert!(
        SUMMARIZER_INSTRUCTION.contains("Current work"),
        "{SUMMARIZER_INSTRUCTION}"
    );
    assert!(
        SUMMARIZER_INSTRUCTION.contains("Pending"),
        "{SUMMARIZER_INSTRUCTION}"
    );
    assert!(
        SUMMARIZER_INSTRUCTION.contains("Key files"),
        "{SUMMARIZER_INSTRUCTION}"
    );
    assert!(
        SUMMARIZER_INSTRUCTION.contains("plain-text"),
        "{SUMMARIZER_INSTRUCTION}"
    );
}

#[tokio::test]
async fn test_llm_summarizer_produces_summary() {
    let resp = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "This is a summary of the conversation.".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![resp]));
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("do the task")),
        ev(s, EventId::new(), assistant("working on it")),
        ev(s, EventId::new(), assistant("done")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert!(outcome.text.contains("summary"));
}

/// Every answered batch bills the endpoint, so the pass reports the summed
/// usage with the model that ran it. Without this the compaction call spends
/// tokens no session record accounts for.
#[tokio::test]
async fn test_llm_summarizer_reports_spend() {
    let resp = |input: u32, output: u32| CompletionResponse {
        output: vec![OutputItem::Text { text: "s".into() }],
        usage: Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::default()
        },
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![
        resp(10, 1),
        resp(20, 2),
        resp(30, 3),
    ]));
    let mut summarizer = LlmSummarizer::new(provider, "test".into());
    // A one-token budget splits the three events into three batches.
    summarizer.batch_token_limit = 1;
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("do the task")),
        ev(s, EventId::new(), assistant("working on it")),
        ev(s, EventId::new(), assistant("done")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    let spend = outcome.spend.expect("the pass called the endpoint");
    assert_eq!(spend.model, "test", "the model that billed is carried");
    assert_eq!(
        spend.usage.input_tokens, 60,
        "every batch's input adds to the pass"
    );
    assert_eq!(
        spend.usage.output_tokens, 6,
        "and every batch's output adds"
    );
}

/// A pass whose first batch answered still reports the spend it incurred when
/// a later batch fails and the deterministic fallback takes over. Without
/// this the first call's tokens would vanish from the account.
#[tokio::test]
async fn test_llm_summarizer_keeps_spend() {
    struct HalfProvider {
        calls: AtomicUsize,
    }
    impl ModelProvider for HalfProvider {
        fn complete(
            &self,
            _req: CompletionRequest,
        ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
            let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                if first {
                    Ok(CompletionResponse {
                        output: vec![OutputItem::Text { text: "s".into() }],
                        usage: Usage {
                            input_tokens: 10,
                            output_tokens: 1,
                            ..Usage::default()
                        },
                        model: "test".into(),
                        finish_reason: None,
                    })
                } else {
                    Err(ProviderError::Unknown("second batch failed".into()))
                }
            })
        }
        fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
            Box::pin(iter(Vec::new()))
        }
        fn capabilities(&self) -> ModelCapabilities {
            ModelCapabilities::default()
        }
    }
    let provider: Arc<dyn ModelProvider> = Arc::new(HalfProvider {
        calls: AtomicUsize::new(0),
    });
    let mut summarizer = LlmSummarizer::new(provider, "test".into());
    // A one-token budget splits the three events into three batches: the
    // first answers, the second fails.
    summarizer.batch_token_limit = 1;
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("do the task")),
        ev(s, EventId::new(), assistant("working on it")),
        ev(s, EventId::new(), assistant("done")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert!(
        outcome.text.contains("Earlier conversation"),
        "the deterministic fallback took over: {}",
        outcome.text
    );
    let spend = outcome.spend.expect("the answered batch billed");
    assert_eq!(spend.usage.input_tokens, 10, "the answered batch's input");
    assert_eq!(spend.usage.output_tokens, 1, "and its output");
}

/// A provider that records each request it receives and answers with one
/// fixed text, so a test can assert what the summarizer actually sent.
struct CaptureProvider {
    seen: Mutex<Vec<CompletionRequest>>,
    reply: CompletionResponse,
}

impl CaptureProvider {
    fn text(reply: &str) -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            reply: CompletionResponse {
                output: vec![OutputItem::Text {
                    text: reply.to_string(),
                }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            },
        }
    }
}

impl ModelProvider for CaptureProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.seen.lock().expect("seen").push(req);
        let resp = self.reply.clone();
        Box::pin(async move { Ok(resp) })
    }
    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.seen.lock().expect("seen").push(req);
        stream_from_response(self.reply.clone())
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// The summarizer request carries no cache breakpoints and no boundary offset:
/// its instructions differ from the main conversation's system prompt, its
/// history is a folded span that differs per compaction, and the design rules
/// the compaction path out of the main prompt-cache policy until a measured
/// need says otherwise. The assertion guards the deliberate omission: a future
/// change that copies the main policy here must be that measured decision, not
/// an accident of refactor.
#[tokio::test]
async fn test_request_skips_cache() {
    let provider = Arc::new(CaptureProvider::text("a summary"));
    let summarizer = LlmSummarizer::new(provider.clone(), "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("fold me")),
        ev(s, EventId::new(), assistant("done")),
    ];
    summarizer.summarize(&events, None).await.unwrap();
    let seen = provider.seen.lock().expect("seen");
    assert!(!seen.is_empty(), "the summarizer sent its request");
    for req in seen.iter() {
        assert!(
            req.cache_breakpoints.is_empty(),
            "the compaction request applies no main-loop cache policy"
        );
        assert!(
            req.dynamic_boundary.is_none(),
            "the compaction request declares no static/dynamic split"
        );
    }
}

#[tokio::test]
async fn test_llm_summarizer_fallback_error() {
    struct ErrorProvider;
    impl ModelProvider for ErrorProvider {
        fn complete(
            &self,
            _req: CompletionRequest,
        ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
            Box::pin(async move { Err(ProviderError::Unknown("no llm".into())) })
        }
        fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
            Box::pin(iter(Vec::new()))
        }
        fn capabilities(&self) -> ModelCapabilities {
            ModelCapabilities::default()
        }
    }
    let provider: Arc<dyn ModelProvider> = Arc::new(ErrorProvider);
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("hi")),
        ev(s, EventId::new(), assistant("hello")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert!(
        !outcome.text.is_empty(),
        "heuristic fallback must produce text"
    );
}

#[tokio::test]
async fn test_llm_summarizer_empty_events() {
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("summary"));
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let result = summarizer.summarize(&[], None).await;
    assert!(matches!(result, Err(SummarizeError::Empty)));
}

/// Custom instructions merge into the summarizer prompt (the PreCompact
/// return channel). The LlmSummarizer formats the base instruction + the
/// extra; the provider receives the merged string.
#[tokio::test]
async fn test_llm_summarizer_merges_instructions() {
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("merged summary"));
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("do the task")),
        ev(s, EventId::new(), assistant("working on it")),
    ];
    let outcome = summarizer
        .summarize(&events, Some("focus on the API design"))
        .await
        .unwrap();
    assert!(outcome.text.contains("merged summary"));
}

/// Empty custom instructions fall to the default instruction branch.
#[tokio::test]
async fn test_llm_summarizer_empty_instructions() {
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("summary"));
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("hi")),
        ev(s, EventId::new(), assistant("hello")),
    ];
    let outcome = summarizer.summarize(&events, Some("")).await.unwrap();
    assert!(outcome.text.contains("summary"));
}

/// A provider that returns a response with no text output triggers the
/// heuristic fallback.
#[tokio::test]
async fn test_llm_fallback_no_text() {
    let resp = CompletionResponse {
        output: vec![],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![resp]));
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("hi")),
        ev(s, EventId::new(), assistant("hello")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert!(!outcome.text.is_empty(), "heuristic fallback on no-text");
}

#[test]
fn test_byte_len_spawn_zero() {
    let ev = SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event: SessionEvent::SubagentSpawn {
            child_session_id: "c".into(),
            subagent_type: "explore".into(),
            prompt_summary: "find auth".into(),
            isolation: "worktree".into(),
            policy: "delegate".into(),
            trigger_source: "model:call-1".into(),
            run_in_background: false,
        },
    };
    assert_eq!(event_byte_len(&ev), 0);
}

#[tokio::test]
async fn test_summarizer_uses_plain_prompt() {
    let provider = Arc::new(CaptureProvider::text("clean summary"));
    let summarizer = LlmSummarizer::new(provider.clone(), "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("check tests")),
        ev(s, EventId::new(), assistant("running cargo")),
        ev(
            s,
            EventId::new(),
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "cargo test"}),
            },
        ),
        ev(
            s,
            EventId::new(),
            SessionEvent::tool_result("c1", serde_json::json!({"exit_code": 0})),
        ),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert_eq!(outcome.text, "clean summary");
    let seen = provider.seen.lock().expect("seen");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].input.len(), 1);
    match &seen[0].input[0] {
        InputItem::User { content } => {
            assert!(content.contains("[Tool bash]"));
            assert!(content.contains("Respond with plain text ONLY"));
        }
        other => panic!("expected plain User prompt, got {other:?}"),
    }
}

#[tokio::test]
async fn test_summarizer_rejects_dsml_markup() {
    let leaked = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"bash\">";
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text(leaked));
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("hi")),
        ev(s, EventId::new(), assistant("hello")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert!(
        outcome.text.contains("Earlier conversation context"),
        "leaked tool markup must fall back cleanly: {}",
        outcome.text
    );
    assert!(!outcome.text.contains("DSML"));
}

#[tokio::test]
async fn test_summary_fallback_keeps_checkpoint() {
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("<tool_call>"));
    let summarizer = LlmSummarizer::new(provider, "test".into());
    let s = SessionId::new();
    let events = vec![
        ev(
            s,
            EventId::new(),
            SessionEvent::Summary {
                text: "Prior decision: do not change the storage schema.".into(),
            },
        ),
        ev(s, EventId::new(), assistant("new work")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert!(outcome.text.contains("do not change the storage schema"));
    assert!(!outcome.text.contains("<tool_call>"));
}

#[tokio::test]
async fn test_summarizer_uses_low_effort() {
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("fold me")),
        ev(s, EventId::new(), assistant("done")),
    ];

    let qwen_provider = Arc::new(CaptureProvider::text("qwen summary"));
    let qwen = LlmSummarizer::new(qwen_provider.clone(), "qwen3.7-max".into());
    qwen.summarize(&events, None).await.unwrap();
    {
        let qwen_seen = qwen_provider.seen.lock().expect("seen");
        assert_eq!(qwen_seen[0].settings.enable_thinking, Some(false));
        assert_eq!(qwen_seen[0].settings.thinking_budget, None);
    }

    let ds_provider = Arc::new(CaptureProvider::text("deepseek summary"));
    let ds = LlmSummarizer::new(ds_provider.clone(), "deepseek-v4.1-flash-1017".into());
    ds.summarize(&events, None).await.unwrap();
    let ds_seen = ds_provider.seen.lock().expect("seen");
    assert_eq!(ds_seen[0].settings.reasoning_effort, Some(EffortLevel::Low));
}

#[tokio::test]
async fn test_partial_fallback_keeps_good() {
    let resp = |text: &str, input: u32| CompletionResponse {
        output: vec![OutputItem::Text { text: text.into() }],
        usage: Usage {
            input_tokens: input,
            output_tokens: 4,
            ..Usage::default()
        },
        model: "test".into(),
        finish_reason: None,
    };
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![
        resp("kept summary one", 12),
        resp("<｜DSML｜ calls>", 9),
    ]));
    let mut summarizer = LlmSummarizer::new(provider, "test".into());
    summarizer.batch_token_limit = 1;
    let s = SessionId::new();
    let events = vec![
        ev(s, EventId::new(), user("do the task")),
        ev(s, EventId::new(), assistant("step 1")),
        ev(s, EventId::new(), assistant("step 2")),
    ];
    let outcome = summarizer.summarize(&events, None).await.unwrap();
    assert!(
        outcome.text.contains("kept summary one"),
        "{}",
        outcome.text
    );
    assert!(
        outcome.text.contains("Earlier conversation context"),
        "{}",
        outcome.text
    );
    assert!(!outcome.text.contains("DSML"), "{}", outcome.text);
    let spend = outcome.spend.expect("spend preserved across fallback");
    assert_eq!(spend.usage.input_tokens, 30);
}
