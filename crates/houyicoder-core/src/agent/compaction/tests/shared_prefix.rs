//! Tests for the shared-prefix summary request path.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use houyicoder_api::provider::{ModelProvider, stream_from_response};
use houyicoder_api::tool::Tool;
use houyicoder_async::{PFut, PStream};
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, InputItem, LlmEvent, ModelCapabilities, OutputItem,
    ProviderError, ToolDef, Usage,
};
use houyicoder_session::SessionStore;

use crate::agent::Runner;
use crate::agent::compaction::LlmSummarizer;
use crate::agent::compaction::manifest::{
    SummarizeError, Summarizer, SummarizerSpend, SummaryOutcome,
};
use crate::agent::compaction::summarization::{SUMMARIZER_INSTRUCTION, shared_summary_instruction};
use crate::agent::runner_config::RunnerConfig;
use crate::agent::tool_runtime::registry::{ToolRegistry, ToolSource};

fn text_response(text: &str, model: &str) -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: text.to_string(),
        }],
        usage: Usage::default(),
        model: model.to_string(),
        finish_reason: None,
    }
}

/// A provider that records every request and serves scripted replies for
/// streaming turn calls and non-streaming summary calls.
struct ScriptedProvider {
    requests: Mutex<Vec<CompletionRequest>>,
    complete_replies: Mutex<VecDeque<Result<CompletionResponse, ProviderError>>>,
}

impl ScriptedProvider {
    fn new(complete_replies: Vec<Result<CompletionResponse, ProviderError>>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            complete_replies: Mutex::new(complete_replies.into()),
        }
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.requests.lock().unwrap().push(req);
        let reply = self
            .complete_replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(text_response("shared summary", "test-model")));
        Box::pin(async move { reply })
    }

    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.requests.lock().unwrap().push(req);
        stream_from_response(text_response("done", "test-model"))
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A tool source with one declaration so the request carries a non-empty
/// tools array to compare.
struct OneToolSource;

impl ToolSource for OneToolSource {
    fn tool_defs(&self) -> Vec<ToolDef> {
        vec![ToolDef {
            name: "read_file".into(),
            description: "read a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }]
    }

    fn get(&self, _name: &str) -> Option<Arc<dyn Tool>> {
        None
    }
}

fn seeded_events(session: SessionId) -> Vec<SessionLogEntry> {
    let mut events = vec![SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "do work".into(),
        },
    }];
    for i in 0..6 {
        events.push(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("turn {i}"),
                thinking: None,
            },
        });
    }
    events
}

async fn store_with_events(events: &[SessionLogEntry]) -> Arc<SessionStore> {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    for event in events {
        store.append(event.clone()).await.unwrap();
    }
    store
}

async fn seeded_store() -> (Arc<SessionStore>, SessionId) {
    let session = SessionId::new();
    let events = seeded_events(session);
    (store_with_events(&events).await, session)
}

fn production_runner(store: Arc<SessionStore>, provider: Arc<ScriptedProvider>) -> Runner {
    let tools = ToolRegistry::new().with_source(Arc::new(OneToolSource));
    Runner::new(
        store,
        provider.clone(),
        tools,
        RunnerConfig {
            model: "test-model".into(),
            instructions: "project rules".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    )
    .with_summarizer(Arc::new(LlmSummarizer::new(provider, "test-model".into())))
}

/// A summarizer that returns a fixed summary and spend, so a control runner
/// produces the same manifest without running the shared-prefix summary read.
struct StubSummarizer {
    summary: String,
    spend: Option<SummarizerSpend>,
}

impl Summarizer for StubSummarizer {
    fn summarize<'a>(
        &'a self,
        _events: &'a [SessionLogEntry],
        _custom_instructions: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>> {
        let outcome = Ok(SummaryOutcome {
            text: self.summary.clone(),
            spend: self.spend.clone(),
        });
        Box::pin(async move { outcome })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Assert the input never carries two user items in a row.
fn assert_no_adjacent_user(input: &[InputItem], label: &str) {
    for pair in input.windows(2) {
        assert!(
            !matches!(
                (&pair[0], &pair[1]),
                (InputItem::User { .. }, InputItem::User { .. })
            ),
            "{label}: consecutive user items would be rejected by the provider"
        );
    }
}

/// The payload of one scripted shared summary reply.
fn shared_reply() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: "shared summary".into(),
        }],
        usage: Usage {
            input_tokens: 1_234,
            output_tokens: 56,
            ..Default::default()
        },
        model: "test-model".into(),
        finish_reason: Some("stop".into()),
    }
}

/// Collect the compaction-marked usage rows a session recorded.
async fn compaction_usage(store: &SessionStore, session: SessionId) -> Vec<(u64, u64)> {
    store
        .replay(session)
        .await
        .unwrap()
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::TurnUsage {
                compaction: true,
                input_tokens,
                output_tokens,
                ..
            } => Some((*input_tokens, *output_tokens)),
            _ => None,
        })
        .collect()
}

/// The summary request reuses the exact prefix of the turn request right
/// before it, then appends one user instruction naming the kept tail.
#[tokio::test]
async fn test_summary_prefix_matches_turn() {
    let (store, session) = seeded_store().await;
    let provider = Arc::new(ScriptedProvider::new(vec![Ok(CompletionResponse {
        output: vec![OutputItem::Text {
            text: "shared summary".into(),
        }],
        usage: Usage {
            input_tokens: 1_234,
            output_tokens: 56,
            ..Default::default()
        },
        model: "test-model".into(),
        finish_reason: Some("stop".into()),
    })]));
    let runner = production_runner(store.clone(), provider.clone());
    runner.run(session, "next turn".into()).await.unwrap();
    let outcome = runner.compact(session).await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "one turn call and one summary call");
    let turn_request = &requests[0];
    let summary_request = &requests[1];
    assert_eq!(summary_request.model, turn_request.model);
    assert_eq!(summary_request.instructions, turn_request.instructions);
    assert_eq!(summary_request.tools, turn_request.tools);
    let prefix = turn_request.input.len();
    assert!(
        summary_request.input.len() > prefix,
        "a summary request extends the turn input"
    );
    assert_eq!(
        &summary_request.input[..prefix],
        &turn_request.input[..],
        "the summary request shares the turn prefix byte for byte"
    );
    let Some(InputItem::User { content }) = summary_request.input.last() else {
        panic!("the summary instruction is the trailing user item");
    };
    assert!(
        content.contains("most recent 4 assistant turns"),
        "the instruction names the kept tail: {content}"
    );
    assert!(
        content.contains("do NOT call any tools"),
        "the instruction forbids tool calls: {content}"
    );
    assert_no_adjacent_user(&summary_request.input, "summary request");
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    assert!(
        manifest
            .summary
            .expect("summary present")
            .contains("shared summary"),
        "the shared reply becomes the summary"
    );
    let replay = store.replay(session).await.unwrap();
    let marked: Vec<_> = replay
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::TurnUsage {
                compaction: true,
                input_tokens,
                output_tokens,
                ..
            } => Some((*input_tokens, *output_tokens)),
            _ => None,
        })
        .collect();
    assert_eq!(
        marked,
        vec![(1_234, 56)],
        "the shared pass records its spend as compaction usage"
    );
}

/// A summary pass at the start of a new user turn reads the history the last
/// turn request cached: the unanswered input stays out of the summary request,
/// and the instruction lands as its own trailing user item.
#[tokio::test]
async fn test_summary_skips_unanswered_turn() {
    let (store, session) = seeded_store().await;
    let provider = Arc::new(ScriptedProvider::new(vec![Ok(shared_reply())]));
    let runner = production_runner(store.clone(), provider.clone());
    runner.run(session, "first turn".into()).await.unwrap();
    store
        .append(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "next turn input".into(),
            },
        })
        .await
        .unwrap();
    runner.compact(session).await.unwrap();
    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "one turn call and one shared summary call"
    );
    let turn_request = &requests[0];
    let request = &requests[1];
    assert_eq!(request.instructions, turn_request.instructions);
    assert_eq!(request.tools, turn_request.tools);
    assert!(
        request.input.starts_with(&turn_request.input),
        "the summary request reuses the last turn request prefix"
    );
    assert!(
        !request.input.iter().any(|item| matches!(
            item,
            InputItem::User { content } if content.contains("next turn input")
        )),
        "the unanswered new input stays out of the summary request"
    );
    let Some(InputItem::User { content }) = request.input.last() else {
        panic!("the summary instruction is the trailing user item");
    };
    assert_eq!(content, &shared_summary_instruction(None, 4));
    assert_no_adjacent_user(&request.input, "summary request");
}

/// The summary instruction merges into a trailing user item instead of
/// appending a second user item the provider would reject.
#[tokio::test]
async fn test_summary_merges_meta_user() {
    let (store, session) = seeded_store().await;
    let reminder = "resume directly";
    store
        .append(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::MetaUser {
                text: reminder.into(),
            },
        })
        .await
        .unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![Ok(shared_reply())]));
    let runner = production_runner(store.clone(), provider.clone());
    runner.compact(session).await.unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 1, "one shared summary call");
    let request = &requests[0];
    assert_no_adjacent_user(&request.input, "trailing user merge");
    let Some(InputItem::User { content }) = request.input.last() else {
        panic!("the merged instruction stays on the trailing user item");
    };
    let expected = format!("{reminder}\n\n{}", shared_summary_instruction(None, 4));
    assert_eq!(
        content, &expected,
        "the merged item is the trailing user text plus the instruction"
    );
}

/// A billed shared reply that is discarded still records its spend, merged
/// with a fallback call that is billed, or alone when the fallback fails.
#[tokio::test]
async fn test_unusable_summary_records_spend() {
    let tool_call = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            input: serde_json::json!({}),
        }],
        usage: Usage {
            input_tokens: 777,
            output_tokens: 11,
            ..Default::default()
        },
        model: "test-model".into(),
        finish_reason: Some("tool_use".into()),
    };
    let fallback = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "batch summary".into(),
        }],
        usage: Usage {
            input_tokens: 200,
            output_tokens: 20,
            ..Default::default()
        },
        model: "test-model".into(),
        finish_reason: Some("stop".into()),
    };
    let (store, session) = seeded_store().await;
    let provider = Arc::new(ScriptedProvider::new(vec![
        Ok(tool_call.clone()),
        Ok(fallback),
    ]));
    let runner = production_runner(store.clone(), provider);
    runner.compact(session).await.unwrap();
    assert_eq!(
        compaction_usage(&store, session).await,
        vec![(977, 31)],
        "the discarded shared reply and the fallback call both bill the pass"
    );

    let failing_tool_call = CompletionResponse {
        usage: Usage {
            input_tokens: 555,
            output_tokens: 5,
            ..Default::default()
        },
        ..tool_call
    };
    let (store, session) = seeded_store().await;
    let provider = Arc::new(ScriptedProvider::new(vec![
        Ok(failing_tool_call),
        Err(ProviderError::Network),
    ]));
    let runner = production_runner(store.clone(), provider);
    let outcome = runner.compact(session).await.expect("compact runs");
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    assert!(
        manifest
            .summary
            .as_deref()
            .unwrap_or_default()
            .contains("Earlier conversation context"),
        "a failed fallback keeps the heuristic summary"
    );
    assert_eq!(
        compaction_usage(&store, session).await,
        vec![(555, 5)],
        "the discarded shared reply's spend is still recorded"
    );
}

/// A shared compaction summary leaves the next main-loop request byte for
/// byte identical to a control run that produced the same summary without
/// the shared-prefix read.
#[tokio::test]
async fn test_compaction_keeps_next_request() {
    let shared_usage = Usage {
        input_tokens: 1_234,
        output_tokens: 56,
        ..Default::default()
    };
    let session = SessionId::new();
    let events = seeded_events(session);
    let store_a = store_with_events(&events).await;
    let store_b = store_with_events(&events).await;
    let provider_a = Arc::new(ScriptedProvider::new(vec![Ok(shared_reply())]));
    let runner_a = production_runner(store_a, provider_a.clone());
    let provider_b = Arc::new(ScriptedProvider::new(Vec::new()));
    let tools = ToolRegistry::new().with_source(Arc::new(OneToolSource));
    let runner_b = Runner::new(
        store_b,
        provider_b.clone(),
        tools,
        RunnerConfig {
            model: "test-model".into(),
            instructions: "project rules".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    )
    .with_summarizer(Arc::new(StubSummarizer {
        summary: "shared summary".into(),
        spend: Some(SummarizerSpend {
            model: "test-model".into(),
            usage: shared_usage,
        }),
    }));

    runner_a.run(session, "turn one".into()).await.unwrap();
    runner_a.compact(session).await.unwrap();
    runner_a.run(session, "after compact".into()).await.unwrap();
    runner_b.run(session, "turn one".into()).await.unwrap();
    runner_b.compact(session).await.unwrap();
    runner_b.run(session, "after compact".into()).await.unwrap();

    let requests_a = provider_a.requests();
    let requests_b = provider_b.requests();
    assert_eq!(requests_a.len(), 3, "turn, summary, turn");
    assert_eq!(
        requests_b.len(),
        2,
        "the control never runs the shared path"
    );
    assert_eq!(
        requests_a[0], requests_b[0],
        "the first turn request bytes are unchanged"
    );
    assert_eq!(
        requests_a[2], requests_b[1],
        "the request after the shared compaction is unchanged"
    );
}

/// Every unusable shared reply falls back to the batched summarizer.
#[tokio::test]
async fn test_summary_fallback_branches() {
    fn fallback_reply() -> CompletionResponse {
        text_response("batch summary", "test-model")
    }
    let cases: Vec<(&str, Result<CompletionResponse, ProviderError>)> = vec![
        (
            "tool call",
            Ok(CompletionResponse {
                output: vec![OutputItem::ToolCall {
                    id: "c1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({}),
                }],
                usage: Usage::default(),
                model: "test-model".into(),
                finish_reason: Some("tool_use".into()),
            }),
        ),
        (
            "tool markup",
            Ok(text_response("<tool_call>x</tool_call>", "test-model")),
        ),
        ("empty text", Ok(text_response("", "test-model"))),
        (
            "truncated",
            Ok(CompletionResponse {
                output: vec![OutputItem::Text {
                    text: "half a summary".into(),
                }],
                usage: Usage::default(),
                model: "test-model".into(),
                finish_reason: Some("length".into()),
            }),
        ),
        ("provider error", Err(ProviderError::Network)),
    ];
    for (label, bad_reply) in cases {
        let (store, session) = seeded_store().await;
        let provider = Arc::new(ScriptedProvider::new(vec![bad_reply, Ok(fallback_reply())]));
        let runner = production_runner(store.clone(), provider.clone());
        let outcome = runner.compact(session).await.expect("compact runs");
        let manifest = store
            .read_checkpoint(outcome.manifest_id)
            .await
            .expect("read checkpoint");
        assert!(
            manifest
                .summary
                .as_deref()
                .unwrap_or_default()
                .contains("batch summary"),
            "{label}: the batched summarizer produced the summary"
        );
        let requests = provider.requests();
        assert_eq!(
            requests.len(),
            2,
            "{label}: one shared call then one batched call"
        );
        assert_eq!(
            requests[1].instructions, SUMMARIZER_INSTRUCTION,
            "{label}: the fallback uses the batched summarizer prompt"
        );
        assert!(
            requests[1].tools.is_empty(),
            "{label}: the batched call carries no tools"
        );
    }
}
