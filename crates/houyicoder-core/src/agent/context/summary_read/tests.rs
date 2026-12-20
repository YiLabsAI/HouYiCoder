use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use houyicoder_context::{ContextBackend, EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use serde_json::json;

use super::ContextBuilder;
use crate::agent::context::AssemblyInput;
use crate::agent::context::cache_liveness::{CacheLivenessRetentionPolicy, CachedPrefixState};
use crate::agent::context::retention::{
    BudgetedRetentionPolicy, RetentionContext, RetentionDecision, RetentionPolicy,
};

#[derive(Default)]
struct RecordingPolicy {
    bytes: Mutex<usize>,
    content: Mutex<usize>,
    budgets: Mutex<usize>,
    read_content: Mutex<usize>,
}

impl RetentionPolicy for RecordingPolicy {
    fn decide(&self, _ctx: &RetentionContext<'_>) -> RetentionDecision {
        RetentionDecision::Materialize
    }

    fn record_materialized_bytes(&self, _block_ref: &str, _bytes: usize) {
        *self.bytes.lock().expect("bytes counter") += 1;
    }

    fn record_materialized_content(&self, _block_ref: &str, _content: &[u8]) {
        *self.content.lock().expect("content counter") += 1;
    }

    fn record_read_materialized_content(&self, _block_ref: &str, _content: &[u8]) {
        *self.read_content.lock().expect("read content counter") += 1;
    }

    fn set_turn_budget(&self, _tokens: u32) {
        *self.budgets.lock().expect("budget counter") += 1;
    }
}

impl RecordingPolicy {
    fn reset(&self) {
        *self.bytes.lock().expect("bytes counter") = 0;
        *self.content.lock().expect("content counter") = 0;
        *self.budgets.lock().expect("budget counter") = 0;
        *self.read_content.lock().expect("read content counter") = 0;
    }

    fn counts(&self) -> (usize, usize, usize, usize) {
        (
            *self.bytes.lock().expect("bytes counter"),
            *self.content.lock().expect("content counter"),
            *self.budgets.lock().expect("budget counter"),
            *self.read_content.lock().expect("read content counter"),
        )
    }
}

fn block_events(hash: &str, bytes: usize) -> Vec<SessionLogEntry> {
    let session = SessionId::new();
    let make = |event| SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event,
    };
    vec![
        make(SessionEvent::UserInput {
            text: "inspect".into(),
        }),
        make(SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: None,
        }),
        make(SessionEvent::ToolCall {
            call_id: "call-1".into(),
            tool: "read_file".into(),
            input: json!({}),
        }),
        make(SessionEvent::ToolResult {
            call_id: "call-1".into(),
            output: json!({
                "block_ref": hash,
                "preview": "short",
                "bytes": bytes,
                "hint": "search the conversation to read it",
            }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        }),
    ]
}

fn seeded_backend() -> (InMemoryBackend, Vec<SessionLogEntry>) {
    let backend = InMemoryBackend::new();
    let payload = serde_json::to_vec(&json!({"rows": ["alpha", "beta"]})).expect("payload");
    let hash = pollster::block_on(backend.block_put(payload.clone())).expect("block put");
    let events = block_events(&hash.0, payload.len());
    (backend, events)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

/// Two tool results sized so the first fills most of the per-turn budget and
/// the second crosses it, exercising the budget admission boundary.
fn two_block_backend() -> (InMemoryBackend, Vec<SessionLogEntry>) {
    let backend = InMemoryBackend::new();
    let session = SessionId::new();
    let make = |event| SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event,
    };
    let mut events = vec![make(SessionEvent::UserInput {
        text: "inspect".into(),
    })];
    for index in 0..2 {
        let call_id = format!("call-{index}");
        let payload = serde_json::to_vec(&json!({"rows": "alpha beta gamma delta ".repeat(320)}))
            .expect("payload");
        let hash = pollster::block_on(backend.block_put(payload.clone())).expect("block put");
        events.push(make(SessionEvent::AssistantMessage {
            text: String::new(),
            thinking: None,
        }));
        events.push(make(SessionEvent::ToolCall {
            call_id: call_id.clone(),
            tool: "read_file".into(),
            input: json!({}),
        }));
        events.push(make(SessionEvent::ToolResult {
            call_id,
            output: json!({
                "block_ref": hash.0,
                "preview": format!("preview {index}"),
                "bytes": payload.len(),
                "hint": "search the conversation to read it",
            }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        }));
    }
    (backend, events)
}

#[tokio::test]
async fn test_summary_read_keeps_budget() {
    let (backend, events) = seeded_backend();
    let builder = ContextBuilder::new();
    builder.set_model_window(200_000);
    let policy = Arc::new(RecordingPolicy::default());
    builder.set_retention_policy(policy.clone());
    let input = AssemblyInput::default();

    let turn = builder.build_for_turn(&events, None, Some(&backend), &input, false);
    let recorded = policy.counts();
    assert!(recorded.0 > 0, "the turn reports the materialized size");
    assert!(recorded.1 > 0, "the turn reports the materialized content");
    assert!(recorded.2 > 0, "the turn sets the materialization budget");
    assert_eq!(recorded.3, 0, "the turn records no read-only accounting");
    let measurement = builder.last_measurement();

    policy.reset();
    let summary = builder.build_for_summary(&events, None, Some(&backend), &input);
    let recorded = policy.counts();
    assert_eq!(
        (recorded.0, recorded.1, recorded.2),
        (0, 0, 0),
        "the read-only pass reports no size, content, or budget"
    );
    assert!(
        recorded.3 > 0,
        "the read-only pass accounts its own read for the budget replay"
    );
    assert_eq!(
        builder.last_measurement(),
        measurement,
        "the read-only pass leaves the cached measurement alone"
    );
    assert_eq!(
        summary.messages, turn.messages,
        "the summary pass reads the same history the turn sends"
    );

    let again = builder.build_for_turn(&events, None, Some(&backend), &input, false);
    assert_eq!(
        again.messages, turn.messages,
        "the turn request bytes are unchanged after the summary read"
    );
}

#[tokio::test]
async fn test_summary_read_keeps_state() {
    let (backend, events) = seeded_backend();
    let builder = ContextBuilder::new();
    builder.set_model_window(200_000);
    let state = Arc::new(CachedPrefixState::new());
    let now = now_ms();
    state.seed_turn(now, Some(800));
    let liveness = CacheLivenessRetentionPolicy::new(state.clone());
    let budgeted = BudgetedRetentionPolicy::new(Arc::new(liveness), builder.tokenizer_clone());
    builder.set_retention_policy(Arc::new(budgeted));
    let input = AssemblyInput::default();

    let _turn = builder.build_for_turn(&events, None, Some(&backend), &input, false);
    let decisions = state.decision_snapshot();
    assert!(!decisions.is_empty(), "the live turn holds a decision");
    assert!(
        state.drain_if_dirty().is_some(),
        "the live turn reports its decision"
    );
    let measurement = builder.last_measurement();

    // A partial collapse keeps the cache live but arms a full recompute.
    state.record_turn(now + 1, 300);
    let _summary = builder.build_for_summary(&events, None, Some(&backend), &input);
    assert_eq!(
        state.decision_snapshot(),
        decisions,
        "the summary read leaves held decisions and the pending recompute alone"
    );
    assert!(
        state.drain_if_dirty().is_none(),
        "the summary read stores no decision row"
    );
    assert_eq!(
        builder.last_measurement(),
        measurement,
        "the summary read leaves the last measurement"
    );

    let _next = builder.build_for_turn(&events, None, Some(&backend), &input, false);
    assert!(
        state.retention_demoted(),
        "the turn after the summary read still consumes the pending recompute"
    );
}

#[tokio::test]
async fn test_summary_read_same_forms() {
    let (backend, events) = two_block_backend();
    let builder = ContextBuilder::new();
    builder.set_model_window(200_000);
    let state = Arc::new(CachedPrefixState::new());
    state.seed_turn(now_ms(), Some(800));
    let liveness = CacheLivenessRetentionPolicy::new(state.clone());
    let budgeted = BudgetedRetentionPolicy::new(Arc::new(liveness), builder.tokenizer_clone());
    builder.set_retention_policy(Arc::new(budgeted));
    let input = AssemblyInput::default();

    let turn = builder.build_for_turn(&events, None, Some(&backend), &input, false);
    let summary = builder.build_for_summary(&events, None, Some(&backend), &input);
    assert_eq!(
        summary.messages, turn.messages,
        "the read-only replay makes the same budget admissions as the turn"
    );
    let rendered = format!("{:?}", turn.messages);
    assert!(
        rendered.contains("preview 1"),
        "the second block crosses the budget and reaches the turn as a preview"
    );
}
