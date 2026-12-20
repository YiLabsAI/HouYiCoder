//! End-to-end compaction pipeline integration tests.

use std::sync::Arc;

use houyicoder_api::provider::{ModelProvider, stream_from_response};
use houyicoder_api::session::SessionLog;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::{PFut, PStream};
use houyicoder_context::{
    CheckpointId, CheckpointManifest, ContextBackend, Disposition, EventId, SessionEvent,
    SessionId, SessionLogEntry, TurnGroup,
};
use houyicoder_core::agent::RunError;
use houyicoder_core::agent::RunOutcome;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{
    CompactionOutcome, ConversationSearchTool, Runner, SummarizeError, Summarizer, SummaryOutcome,
    ToolRegistry,
};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, LlmEvent, ModelCapabilities, OutputItem, ProviderError,
    Usage,
};
use houyicoder_session::SessionStore;
use std::any::Any;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicU64, Ordering};

/// A minimal canned-response provider. The compact path never calls it (the
/// FixedSummarizer handles the summary), but Runner construction requires one.
struct CannedProvider;

impl ModelProvider for CannedProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        let resp = CompletionResponse {
            output: vec![OutputItem::Text { text: "ok".into() }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        };
        Box::pin(async move { Ok(resp) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let resp = CompletionResponse {
            output: vec![OutputItem::Text { text: "ok".into() }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        };
        stream_from_response(resp)
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// Seed a session store with a folded UserInput + a verbatim AssistantMessage,
/// plus a manifest that Summarizes the UserInput. The tool replays the full
/// log (both events) but the assembled context would fold the UserInput; a search
/// for the folded keyword lands a match in the Summarized span.
async fn seed_folded_session() -> (Arc<SessionStore>, SessionId) {
    let session = SessionId::new();
    let backend = InMemoryBackend::new();
    let folded = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "remember the migration plan".into(),
        },
    };
    let verbatim = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 1,
        prev_hash: None,
        event: SessionEvent::AssistantMessage {
            text: "latest response".into(),
            thinking: None,
        },
    };
    backend.append(folded.clone()).await.unwrap();
    backend.append(verbatim.clone()).await.unwrap();
    let manifest = CheckpointManifest {
        id: CheckpointId::new(),
        session,
        last_event: verbatim.id,
        summary: Some("folded earlier turns".into()),
        plan: vec![TurnGroup {
            turn_id: folded.id,
            disposition: Disposition::Summarized,
            event_ids: vec![folded.id],
        }],
        ts: 0,
    };
    backend.write_checkpoint(manifest).await.unwrap();
    let store = Arc::new(SessionStore::new(Box::new(backend)));
    (store, session)
}

/// A shared log handle coerced from the concrete store so the tool + the
/// runner share one session log.
fn log_handle(store: &Arc<SessionStore>) -> Arc<dyn SessionLog> {
    store.clone()
}

/// The conversation recall tool searches the full raw log (including
/// compacted-out detail) and bumps the recall meter when a match lands in the
/// Summarized span. A folded event the assembled context no longer shows is still
/// recallable, and the recall counts toward the meter.
#[tokio::test]
async fn test_search_finds_compacted_detail() {
    let (store, session) = seed_folded_session().await;
    let runner = Runner::new(
        store.clone(),
        Arc::new(CannedProvider),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: String::new(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    let meter = runner.recall_meter();
    let tool = ConversationSearchTool::new(log_handle(&store), meter.clone());
    let ctx = ToolCtx::new("call_1").with_session(session);
    let out = tool
        .execute(ctx, serde_json::json!({"query": "migration"}))
        .await
        .expect("ok");
    let text = out.to_string();
    assert!(
        text.contains("migration plan"),
        "folded detail is recalled: {text}"
    );
    assert!(
        text.contains("1 in compacted detail"),
        "folded-match count surfaces: {text}"
    );
    assert_eq!(
        meter.load(Ordering::Relaxed),
        1,
        "recall meter bumped for the folded match"
    );
}

/// Seed a session with more assistant turns than the default tail_turns (4)
/// so a compaction's own manifest folds the older turns. Used for the
/// recall-rate test, which needs compact to fold at least one event.
async fn seed_rich_session() -> (Arc<SessionStore>, SessionId) {
    let session = SessionId::new();
    let backend = InMemoryBackend::new();
    for i in 0..6 {
        let u = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: i as u64 * 2,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        };
        let a = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: i as u64 * 2 + 1,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("answer {i}"),
                thinking: None,
            },
        };
        backend.append(u).await.unwrap();
        backend.append(a).await.unwrap();
    }
    let store = Arc::new(SessionStore::new(Box::new(backend)));
    (store, session)
}

/// After conversation_search bumps the meter, a compaction snapshots it and
/// the CompactionOutcome carries a non-None recall rate (recalls / folded
/// count). The rate is computed from the same meter the tool bumps, not a
/// separate channel; the snapshot resets the meter for the next interval.
#[tokio::test]
async fn test_recall_rate_in_report() {
    let (store, session) = seed_rich_session().await;
    let runner = Runner::new(
        store.clone(),
        Arc::new(CannedProvider),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: String::new(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    // Simulate prior recalls: bump the meter as the tool would on folded
    // matches. The compaction snapshots + resets, then normalizes by its own
    // folded count.
    runner.recall_meter().store(2, Ordering::Relaxed);
    let outcome: CompactionOutcome = runner.compact(session).await.expect("compact");
    assert!(
        outcome.folded_count > 0,
        "fixture must fold at least one event for a rate"
    );
    let rate = outcome
        .recall_rate
        .expect("recall rate populated after meter bumps");
    let expected = 2.0 / outcome.folded_count as f64;
    assert!(
        (rate - expected).abs() < 1e-9,
        "rate {rate} == recalls 2 / folded {}: expected {expected}",
        outcome.folded_count
    );
    assert_eq!(
        runner.recall_meter().load(Ordering::Relaxed),
        0,
        "meter reset after snapshot"
    );
}

/// A turn range filters to events in [start, end); events outside the range
/// are absent. Pins the turn-range retrieval path.
#[tokio::test]
async fn test_search_filters_turn_range() {
    let session = SessionId::new();
    let backend = InMemoryBackend::new();
    for t in ["zero", "one", "two", "three"] {
        let ev = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput { text: t.into() },
        };
        backend.append(ev).await.unwrap();
    }
    let store = Arc::new(SessionStore::new(Box::new(backend)));
    let meter = Arc::new(AtomicU32::new(0));
    let tool = ConversationSearchTool::new(log_handle(&store), meter);
    let ctx = ToolCtx::new("call_1").with_session(session);
    let out = tool
        .execute(ctx, serde_json::json!({"turns": {"start": 1, "end": 3}}))
        .await
        .expect("ok");
    let text = out.to_string();
    assert!(text.contains("one"), "range includes one: {text}");
    assert!(text.contains("two"), "range includes two: {text}");
    assert!(!text.contains("zero"), "range excludes zero: {text}");
    assert!(!text.contains("three"), "range excludes three: {text}");
}

// --- re-derivable compaction backbone ---

/// A summarizer returning a fixed string, so the LLM narrative is
/// deterministic and the backbone merge and conflict rate are testable
/// without a provider. The backbone path runs against whatever this returns.
struct FixedSummarizer {
    text: String,
}

impl FixedSummarizer {
    fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }
}

impl Summarizer for FixedSummarizer {
    fn summarize<'a>(
        &'a self,
        events: &'a [SessionLogEntry],
        _custom: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>> {
        if events.is_empty() {
            return Box::pin(async move { Err(SummarizeError::Empty) });
        }
        let text = self.text.clone();
        Box::pin(async move { Ok(SummaryOutcome { text, spend: None }) })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A summarizer reporting no events, so a compaction with a prior manifest
/// inherits the prior summary unchanged.
struct EmptySummarizer;

impl Summarizer for EmptySummarizer {
    fn summarize<'a>(
        &'a self,
        _events: &'a [SessionLogEntry],
        _custom: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>> {
        Box::pin(async { Err(SummarizeError::Empty) })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Seed a session whose opening user request is followed by more assistant
/// turns than the default tail, so the first compaction folds the request.
async fn seed_request_session(request: &str) -> (Arc<SessionStore>, SessionId) {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let user = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: request.into(),
        },
    };
    store.append(user).await.unwrap();
    for i in 0..5 {
        let step = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: i + 1,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("step {i}"),
                thinking: None,
            },
        };
        store.append(step).await.unwrap();
    }
    (store, session)
}

/// A 31.7 KB opening request stays in full across two compactions, and a
/// second compaction that inherits the first summary replaces the derived
/// block instead of stacking a second copy.
#[tokio::test]
async fn test_active_request_survives_compaction() {
    let request = format!("task spec: {}", "s".repeat(31_680));
    let (store, session) = seed_request_session(&request).await;
    let runner = backbone_runner(store.clone(), "first narrative");
    let outcome = runner.compact(session).await.expect("first compact");
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    let summary = manifest.summary.expect("summary present");
    assert_eq!(summary.matches(&request).count(), 1, "request kept once");

    let next = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 100,
        prev_hash: None,
        event: SessionEvent::AssistantMessage {
            text: "more".into(),
            thinking: None,
        },
    };
    store.append(next).await.unwrap();
    let runner = Runner::new(
        store.clone(),
        Arc::new(CannedProvider),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: String::new(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    )
    .with_summarizer(Arc::new(EmptySummarizer));
    let outcome = runner.compact(session).await.expect("second compact");
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    let summary = manifest.summary.expect("summary present");
    assert_eq!(
        summary.matches(&request).count(),
        1,
        "the request appears once after the second compaction"
    );
    assert_eq!(
        summary.matches("derived-from-log").count(),
        1,
        "one derived-from-log block after the second compaction"
    );
}

/// A repeated compaction through the heuristic fallback keeps its new note
/// and still carries one derived block.
#[tokio::test]
async fn test_heuristic_keeps_note() {
    let request = format!("task spec: {}", "s".repeat(31_680));
    let (store, session) = seed_request_session(&request).await;
    let runner = backbone_runner(store.clone(), "first narrative");
    runner.compact(session).await.expect("first compact");
    let next = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 100,
        prev_hash: None,
        event: SessionEvent::AssistantMessage {
            text: "more".into(),
            thinking: None,
        },
    };
    store.append(next).await.unwrap();
    let runner = Runner::new(
        store.clone(),
        Arc::new(CannedProvider),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: String::new(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    let outcome = runner.compact(session).await.expect("second compact");
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    let summary = manifest.summary.expect("summary present");
    assert!(
        summary.contains("Earlier conversation context"),
        "heuristic note kept"
    );
    assert_eq!(
        summary.matches("derived-from-log").count(),
        1,
        "one derived-from-log block after the heuristic fallback"
    );
    assert_eq!(
        summary.matches(&request).count(),
        1,
        "the request appears once after the heuristic fallback"
    );
}

/// An oversized request is clipped to head and tail, and the turns window the
/// summary hint names returns the omitted middle.
#[tokio::test]
async fn test_request_hint_reads_middle() {
    let request = format!(
        "{}中{}MIDDLE-TOKEN{}中{}",
        "é".repeat(8_192),
        "m".repeat(5_000),
        "n".repeat(5_000),
        "é".repeat(8_192)
    );
    let (store, session) = seed_request_session(&request).await;
    let runner = backbone_runner(store.clone(), "narrative");
    let outcome = runner.compact(session).await.expect("compact");
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    let summary = manifest.summary.expect("summary present");
    assert!(summary.contains("bytes omitted"), "summary carries hint");
    assert!(
        !summary.contains("MIDDLE-TOKEN"),
        "the middle stays out of the summary"
    );
    let after = summary
        .split("conversation_search turns start=")
        .nth(1)
        .expect("hint names the turns window");
    let mut numbers = after
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let start: usize = numbers.next().unwrap().parse().unwrap();
    let end: usize = numbers.next().unwrap().parse().unwrap();
    let offset: usize = numbers.next().unwrap().parse().unwrap();
    assert_eq!(offset, 8_192, "offset counts characters, not bytes");
    let tool = ConversationSearchTool::new(log_handle(&store), Arc::new(AtomicU32::new(0)));
    let plain = tool
        .execute(
            ToolCtx::new("call_0").with_session(session),
            serde_json::json!({"turns": {"start": start, "end": end}}),
        )
        .await
        .expect("plain turns")
        .to_string();
    assert!(
        !plain.contains("MIDDLE-TOKEN"),
        "the default row clip hides the middle"
    );
    let windowed = tool
        .execute(
            ToolCtx::new("call_1").with_session(session),
            serde_json::json!({"turns": {"start": start, "end": end, "offset": offset}}),
        )
        .await
        .expect("windowed turns")
        .to_string();
    assert!(
        windowed.contains("MIDDLE-TOKEN"),
        "the hinted window returns the omitted middle: {windowed}"
    );
}

/// Seed a session with more assistant turns than the default tail_turns (4) so
/// a compaction folds the older turns, plus an edit tool call touching a known
/// file early enough to land in the folded (Summarized) span (the last 4
/// assistant turns stay verbatim).
async fn seed_backbone_session(file: &str) -> (Arc<SessionStore>, SessionId) {
    let session = SessionId::new();
    let backend = InMemoryBackend::new();
    // Turn 0 — the edit sits here, before the verbatim tail, so it folds.
    let u0 = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "prompt 0".into(),
        },
    };
    let edit = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 1,
        prev_hash: None,
        event: SessionEvent::ToolCall {
            call_id: "edit1".into(),
            tool: "edit".into(),
            input: serde_json::json!({"path": file, "old_string": "x", "new_string": "y"}),
        },
    };
    let a0 = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 2,
        prev_hash: None,
        event: SessionEvent::AssistantMessage {
            text: "answer 0".into(),
            thinking: None,
        },
    };
    backend.append(u0).await.unwrap();
    backend.append(edit).await.unwrap();
    backend.append(a0).await.unwrap();
    // Turns 1..6 — the last 4 stay verbatim, turn 1 + the edit fold.
    for i in 1..6 {
        let u = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: (i as u64 + 1) * 10,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: format!("prompt {i}"),
            },
        };
        let a = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: (i as u64 + 1) * 10 + 1,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("answer {i}"),
                thinking: None,
            },
        };
        backend.append(u).await.unwrap();
        backend.append(a).await.unwrap();
    }
    let store = Arc::new(SessionStore::new(Box::new(backend)));
    (store, session)
}

fn backbone_runner(store: Arc<SessionStore>, summarizer_text: &str) -> Runner {
    Runner::new(
        store,
        Arc::new(CannedProvider),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: String::new(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    )
    .with_summarizer(Arc::new(FixedSummarizer::new(summarizer_text)))
}

/// v1 is add-only: after a compaction the committed summary carries BOTH the
/// LLM narrative AND the derived-from-log backbone block (the LLM path is not
/// shrunk, the backbone is added).
#[tokio::test]
async fn test_adds_backbone_keeps_llm() {
    let (store, session) = seed_backbone_session("src/real.rs").await;
    let runner = backbone_runner(store.clone(), "the LLM summary narrative");
    let outcome = runner.compact(session).await.expect("compact");
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    let summary = manifest.summary.expect("summary present");
    assert!(
        summary.contains("the LLM summary narrative"),
        "LLM narrative kept (add-only): {summary}"
    );
    assert!(
        summary.contains("derived-from-log"),
        "backbone block appended: {summary}"
    );
}

/// On conflict the backbone wins: the LLM summary fabricates a touched file,
/// the backbone block lists only the real touched set, and the conflict rate
/// is non-zero. The LLM narrative keeps its fabrication (the rate measures
/// it); the authoritative backbone block corrects it.
#[tokio::test]
async fn test_backbone_wins_conflict() {
    let (store, session) = seed_backbone_session("src/real.rs").await;
    let runner = backbone_runner(store.clone(), "we edited fake_file.rs earlier");
    let outcome = runner.compact(session).await.expect("compact");
    assert!(
        outcome.conflict_rate.unwrap_or(0.0) > 0.0,
        "conflict rate non-zero for a fabricated path"
    );
    let manifest = store
        .read_checkpoint(outcome.manifest_id)
        .await
        .expect("read checkpoint");
    let summary = manifest.summary.expect("summary present");
    let block = summary
        .split("--- derived-from-log")
        .nth(1)
        .expect("backbone block present");
    assert!(
        block.contains("src/real.rs"),
        "backbone lists the real file"
    );
    assert!(
        !block.contains("fake_file.rs"),
        "backbone does not carry the fabrication"
    );
}

// --- economy gate (proactive compact) ---

/// A process-unique nonce so each test's temp cwd is distinct (parallel
/// nextest runs do not collide on the same directory).
fn unique_nonce() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// A canned provider with a small context window so the economy gate's
/// conservative > 3/5 window condition is reachable in a test without seeding
/// a 100k-token conversation. Returns a fixed final-text response so the run
/// reaches FinalOutput after the proactive compact.
struct SmallWindowProvider {
    window: u32,
}

impl ModelProvider for SmallWindowProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        let resp = CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        };
        Box::pin(async move { Ok(resp) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let resp = CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        };
        stream_from_response(resp)
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            context_window: self.window,
            max_output_tokens: 500,
            ..Default::default()
        }
    }
}

/// The economy gate fires a proactive compact when the assembled context
/// exceeds three fifths of the window and stays below the four-fifths force
/// threshold, and the cost decision (breakeven over the remaining turns) says
/// compact. Pins the proactive path: the run reaches FinalOutput AND a
/// CompactionBoundary event lands in the log (the compact fired before the
/// model call), without hitting the ceiling (overflow-guard) path.
#[tokio::test]
async fn test_economy_gate_fires_compact() {
    let session = SessionId::new();
    let backend = InMemoryBackend::new();
    // Seed 16 turns with 10k-char user text (~2500 tokens each) so the
    // context (~42k) exceeds the economy threshold (3/5 of 60k = 36k) and
    // stays below both the force threshold (4/5 = 48k) and the pre-flight
    // ceiling (60k - 13.5k = 46.5k). Only the economy gate can compact here:
    // it folds 12 turns, keeping the last 4 (~10k) below the ceiling, so the
    // run reaches FinalOutput.
    for i in 0..16 {
        let u = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: i as u64 * 2,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "x".repeat(10_000),
            },
        };
        let a = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: i as u64 * 2 + 1,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("a{i}"),
                thinking: None,
            },
        };
        backend.append(u).await.unwrap();
        backend.append(a).await.unwrap();
    }
    let store = Arc::new(SessionStore::new(Box::new(backend)));
    // Isolate the cwd so the system-prompt walk-up does not read this repo's
    // AGENTS.md (large) — otherwise the system prompt alone blows the window.
    let cwd = temp_dir().join(format!("economy-test-{}", unique_nonce()));
    drop(create_dir_all(&cwd));
    let runner = Runner::new(
        store.clone(),
        Arc::new(SmallWindowProvider { window: 60_000 }),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: String::new(),
            max_turns: 50,
            ..RunnerConfig::default()
        },
    )
    .with_cwd(cwd.clone());
    let result = runner.run(session, "go".into()).await.expect("run");
    assert!(
        matches!(result.outcome, RunOutcome::FinalOutput(_)),
        "run reaches final output after the proactive compact"
    );
    let events = store.replay(session).await.expect("replay");
    let pre_tokens = events.iter().find_map(|e| match &e.event {
        SessionEvent::CompactionBoundary { pre_tokens, .. } => Some(*pre_tokens),
        _ => None,
    });
    let pre_tokens = pre_tokens.expect("economy gate fired a proactive compact");
    assert!(
        pre_tokens > 36_000 && pre_tokens <= 46_500,
        "the boundary belongs to the economy gate, not the pre-flight ceiling: {pre_tokens}"
    );
}

#[tokio::test]
async fn test_overflow_no_progress() {
    let session = SessionId::new();
    let backend = InMemoryBackend::new();
    // Two assistant turns — below the default tail_turns=4, so a compact
    // keeps everything Verbatim (no progress). With a small window + an
    // isolated cwd the assembled context sits over the ceiling threshold.
    for i in 0..2 {
        let u = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: i as u64 * 2,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "x".repeat(400),
            },
        };
        let a = SessionLogEntry {
            id: EventId::new(),
            session,
            ts: i as u64 * 2 + 1,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("a{i}{}", "y".repeat(400)),
                thinking: None,
            },
        };
        backend.append(u).await.unwrap();
        backend.append(a).await.unwrap();
    }
    let store = Arc::new(SessionStore::new(Box::new(backend)));
    let cwd = temp_dir().join(format!("still-over-{}", unique_nonce()));
    drop(create_dir_all(&cwd));
    let runner = Runner::new(
        store.clone(),
        Arc::new(SmallWindowProvider { window: 4_000 }),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: String::new(),
            max_turns: 3,
            ..RunnerConfig::default()
        },
    )
    .with_cwd(cwd);
    let result = runner.run(session, "go".into()).await;
    assert!(
        matches!(result.unwrap_err(), RunError::ContextOverflowNoProgress),
        "no-progress over-ceiling run fails closed"
    );
}
