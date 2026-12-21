//! Recall selection, injected key scan, and injection tests.

use super::*;
use crate::agent::manifest::{CompressPolicy, HeuristicSummarizer, build_manifest};
use houyicoder_api::memory::{MemoryWriteOutcome, RerankOutcome};
use houyicoder_async::PFut;
use houyicoder_context::{CheckpointId, CheckpointManifest, TurnGroup};
use houyicoder_context::{
    Disposition, EventId, MemoryEntry, MemoryError, MemoryRecallOrigin, MemoryScope, MemoryType,
    SessionId,
};
use houyicoder_memory::InMemoryBackend;
use houyicoder_session::SessionStore;
use serde_json::json;
use std::collections::HashSet;
use std::future::pending;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

fn ev(session: SessionId, id: EventId, event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id,
        session,
        ts: 0,
        prev_hash: None,
        event,
    }
}

fn recall(keys: &[&str]) -> SessionEvent {
    let text = "<system-reminder>...</system-reminder>";
    SessionEvent::MemoryRecall {
        text: text.into(),
        keys: keys.iter().map(|s| s.to_string()).collect(),
        bytes: text.len() as u32,
        duration_ms: None,
        origin: Some(MemoryRecallOrigin::Turn),
    }
}

fn failure_recall(keys: &[&str]) -> SessionEvent {
    let mut event = recall(keys);
    if let SessionEvent::MemoryRecall { origin, .. } = &mut event {
        *origin = Some(MemoryRecallOrigin::Failure);
    }
    event
}

fn user(text: &str) -> SessionEvent {
    SessionEvent::UserInput { text: text.into() }
}

fn compaction_boundary() -> SessionEvent {
    SessionEvent::CompactionBoundary {
        checkpoint: CheckpointId::new(),
        pre_tokens: 0,
        post_tokens: 0,
        duration_ms: None,
        origin: None,
    }
}

fn assistant(text: &str) -> SessionEvent {
    SessionEvent::AssistantMessage {
        text: text.into(),
        thinking: None,
    }
}

fn ids(n: usize) -> Vec<EventId> {
    (0..n).map(|_| EventId::new()).collect()
}

#[test]
fn test_scan_collects_all() {
    let s = SessionId::new();
    let ids = ids(3);
    let events = vec![
        ev(s, ids[0], recall(&["alpha"])),
        ev(s, ids[1], recall(&["bravo", "charlie"])),
        ev(s, ids[2], user("query")),
    ];
    let (keys, bytes) = injected_key_scan(&events, None, None);
    assert!(keys.contains("alpha"));
    assert!(keys.contains("bravo"));
    assert!(keys.contains("charlie"));
    assert_eq!(keys.len(), 3);
    let one = "<system-reminder>...</system-reminder>".len();
    assert_eq!(bytes, one * 2);
}

#[test]
fn test_scan_log_falls_back() {
    let s = SessionId::new();
    let text = "<system-reminder>old log recall</system-reminder>";
    let event = SessionLogEntry {
        id: EventId::new(),
        session: s,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::MemoryRecall {
            text: text.into(),
            keys: vec!["old".into()],
            bytes: 0,
            duration_ms: None,
            origin: None,
        },
    };
    let (keys, bytes) = injected_key_scan(&[event], None, None);
    assert!(keys.contains("old"));
    assert_eq!(
        bytes,
        text.len(),
        "old log (bytes=0) falls back to text.len()"
    );
}

#[test]
fn test_scan_excludes_folded() {
    let s = SessionId::new();
    let ids = ids(4);
    let events = vec![
        ev(s, ids[0], recall(&["folded"])),
        ev(s, ids[1], assistant("old")),
        ev(s, ids[2], assistant("boundary")),
        ev(s, ids[3], recall(&["kept"])),
    ];
    let manifest = {
        CheckpointManifest {
            id: CheckpointId::new(),
            session: s,
            last_event: ids[3],
            summary: Some("summary".into()),
            plan: vec![
                TurnGroup {
                    turn_id: ids[0],
                    disposition: Disposition::Summarized,
                    event_ids: vec![ids[0], ids[1]],
                },
                TurnGroup {
                    turn_id: ids[2],
                    disposition: Disposition::Verbatim,
                    event_ids: vec![ids[2], ids[3]],
                },
            ],
            ts: 0,
        }
    };
    let (keys, bytes) = injected_key_scan(&events, Some(&manifest), None);
    assert!(
        !keys.contains("folded"),
        "a Summarized memory-recall must drop out of the injected set"
    );
    assert!(
        keys.contains("kept"),
        "a Verbatim memory-recall must stay in the injected set"
    );
    let one = "<system-reminder>...</system-reminder>".len();
    assert_eq!(bytes, one, "a folded recall's bytes drop out of the total");
}

#[tokio::test]
async fn test_planner_folds_recall() {
    let s = SessionId::new();
    let ids = ids(4);
    let events = vec![
        ev(s, ids[0], recall(&["folded"])),
        ev(s, ids[1], assistant("old turn")),
        ev(s, ids[2], assistant("boundary turn")),
        ev(s, ids[3], assistant("latest turn")),
    ];
    let policy = CompressPolicy {
        tail_turns: 2,
        preserve_recent_tokens: 0,
        large_output_bytes: 0,
    };
    let manifest = build_manifest(&events, &policy, &HeuristicSummarizer, None)
        .await
        .manifest;
    let disp = manifest
        .plan
        .iter()
        .find(|g| g.event_ids.contains(&ids[0]))
        .map(|g| g.disposition)
        .expect("memory-recall event must be in the plan");
    assert_eq!(
        disp,
        Disposition::Summarized,
        "an old memory-recall must take Summarized so compaction folds it"
    );
}

/// A rank stub answering one fixed row per seeded key, plus the bodies
/// the materialize walk reads back.
struct StubProvider {
    rows: Vec<MemoryRankHit>,
    bodies: Vec<MemoryEntry>,
}

impl StubProvider {
    fn new(rows: Vec<MemoryRankHit>, bodies: Vec<MemoryEntry>) -> Self {
        Self { rows, bodies }
    }
}

impl MemoryProvider for StubProvider {
    fn rank_candidates(&self, _q: &str, injected: &HashSet<String>) -> Vec<MemoryRankHit> {
        self.rows
            .iter()
            .filter(|h| !injected.contains(&h.key))
            .cloned()
            .collect()
    }
    fn show_memory(&self, key: &str) -> Option<MemoryEntry> {
        self.bodies.iter().find(|e| e.key == key).cloned()
    }
    fn write_in_scope(
        &self,
        _e: MemoryEntry,
        _scope: MemoryScope,
        _session_id: Option<&str>,
    ) -> Result<MemoryWriteOutcome, MemoryError> {
        Ok(MemoryWriteOutcome::Created)
    }
}

/// A reranker answering one canned outcome and counting its calls.
struct StubReranker {
    outcome: RerankOutcome,
    calls: Arc<AtomicUsize>,
}

impl MemoryReranker for StubReranker {
    fn rerank(&self, _q: &str, _c: &[MemoryRankHit], _limit: usize) -> PFut<'_, RerankOutcome> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let outcome = self.outcome.clone();
        Box::pin(async move { outcome })
    }
}

fn stub_reranker(outcome: RerankOutcome) -> (Arc<dyn MemoryReranker>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let reranker: Arc<dyn MemoryReranker> = Arc::new(StubReranker {
        outcome,
        calls: Arc::clone(&calls),
    });
    (reranker, calls)
}

fn call_count(calls: &AtomicUsize) -> usize {
    calls.load(Ordering::SeqCst)
}

fn hit(key: &str, score: u32) -> MemoryRankHit {
    MemoryRankHit::new(
        key,
        format!("{key} description"),
        MemoryType::Project,
        MemoryScope::Auto,
        0,
        score,
    )
}

fn body(key: &str) -> MemoryEntry {
    MemoryEntry::new(key, format!("{key} body text"), MemoryType::Project)
}

/// A session with one user query already logged, plus a fresh store.
async fn session_with_query(text: &str) -> (Arc<dyn SessionLog>, SessionId) {
    let store: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let session = SessionId::new();
    store
        .append(new_event(
            session,
            SessionEvent::UserInput { text: text.into() },
        ))
        .await
        .expect("append user input");
    (store, session)
}

async fn has_recall(store: &Arc<dyn SessionLog>, session: SessionId) -> bool {
    let view = store.current_view(session).await.expect("view");
    view.events
        .iter()
        .any(|e| matches!(e.event, SessionEvent::MemoryRecall { .. }))
}

/// A no-space CJK query must reach the provider and produce a MemoryRecall
/// event. A whitespace word-count gate would reject it before the provider;
/// this test goes red if that gate returns.
#[tokio::test]
async fn test_cjk_query_reaches_recall() {
    let (store, session) = session_with_query("\u{90E8}\u{7F72}\u{670D}\u{52A1}").await;
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("\u{90E8}\u{7F72}", 2)],
        vec![
            MemoryEntry::new(
                String::from("\u{90E8}\u{7F72}"),
                String::from("body"),
                MemoryType::Feedback,
            )
            .with_meta("desc", 0),
        ],
    ));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(&store, Some(&provider), None, &tasks, &gates, session, None)
        .await
        .expect("recall ok");
    assert!(
        has_recall(&store, session).await,
        "a no-space CJK query must reach the provider, not be dropped by a whitespace gate"
    );
    let view = store.current_view(session).await.expect("view");
    let duration = view.events.iter().find_map(|e| match &e.event {
        SessionEvent::MemoryRecall { duration_ms, .. } => Some(*duration_ms),
        _ => None,
    });
    assert!(
        matches!(duration, Some(Some(_))),
        "the appended recall carries its measured time: {duration:?}"
    );
}

/// A confident lexical selection injects synchronously and never spends
/// a semantic call, even with a reranker installed.
#[tokio::test]
async fn test_confident_skips_rerank() {
    let (store, session) = session_with_query("deploy gate").await;
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("deploy-gate", 3)],
        vec![body("deploy-gate")],
    ));
    let (reranker, calls) = stub_reranker(RerankOutcome::Selected(Vec::new()));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("recall ok");
    assert!(has_recall(&store, session).await, "confident injects");
    assert_eq!(
        call_count(&calls),
        0,
        "a confident lexical selection must not spend a semantic call"
    );
}

/// A zero-hit rank on the initial turn selects synchronously, so the
/// first action receives recalled memory without waiting for step 1.
#[tokio::test]
async fn test_initial_zero_hits_sync() {
    let (store, session) = session_with_query("kettle whistle").await;
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("tea-order", 0)],
        vec![body("tea-order")],
    ));
    let (reranker, calls) = stub_reranker(RerankOutcome::Selected(vec!["tea-order".into()]));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("recall ok");
    // No drain needed: synchronous execution completes before recall returns.
    assert_eq!(
        call_count(&calls),
        1,
        "an initial zero-hit rank must fire the semantic selector synchronously"
    );
    assert!(
        has_recall(&store, session).await,
        "the selected body lands synchronously in the initial turn"
    );
}

/// A zero-hit rank on a non-initial turn must reach the semantic selector in
/// the background; this test asserts the append lands once drained.
#[tokio::test]
async fn test_zero_hits_rerank_selects() {
    let (store, session) = session_with_query("kettle whistle").await;
    store
        .append(new_event(session, assistant("earlier assistant turn")))
        .await
        .expect("append assistant");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("tea-order", 0)],
        vec![body("tea-order")],
    ));
    let (reranker, calls) = stub_reranker(RerankOutcome::Selected(vec!["tea-order".into()]));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("recall ok");
    tasks.drain(Duration::from_secs(1)).await;
    assert_eq!(
        call_count(&calls),
        1,
        "a zero-hit rank must fire the semantic selector"
    );
    assert!(
        has_recall(&store, session).await,
        "the selected body lands as a recall append"
    );
}

/// A confident semantic empty selection injects nothing; the weak lexical
/// rows the model rejected must not sneak in through a fallback.
#[tokio::test]
async fn test_semantic_empty_no_inject() {
    let (store, session) = session_with_query("kettle whistle").await;
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("tea-order", 1)],
        vec![body("tea-order")],
    ));
    let (reranker, _) = stub_reranker(RerankOutcome::Selected(Vec::new()));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("recall ok");
    tasks.drain(Duration::from_secs(1)).await;
    assert!(
        !has_recall(&store, session).await,
        "an empty semantic verdict injects nothing, not the lexical rows"
    );
}

/// Without a reranker a weak lexical signal still injects its matching
/// rows (the deterministic fallback), while a zero-hit rank injects
/// nothing rather than guessing from recency.
#[tokio::test]
async fn test_no_reranker_falls_back() {
    let (store, session) = session_with_query("deploy gate").await;
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("deploy-gate", 1)],
        vec![body("deploy-gate")],
    ));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(&store, Some(&provider), None, &tasks, &gates, session, None)
        .await
        .expect("recall ok");
    assert!(
        has_recall(&store, session).await,
        "a weak lexical hit still injects without a reranker"
    );
    // Zero hits and no reranker: nothing to inject, nothing guessed.
    let (store2, session2) = session_with_query("kettle whistle").await;
    let provider2: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("tea-order", 0)],
        vec![body("tea-order")],
    ));
    super::recall(
        &store2,
        Some(&provider2),
        None,
        &tasks,
        &gates,
        session2,
        None,
    )
    .await
    .expect("recall ok");
    assert!(
        !has_recall(&store2, session2).await,
        "a zero-hit rank without a reranker injects nothing"
    );
}

/// An empty rank (a no-signal query or an empty store) skips the
/// semantic stage entirely and appends nothing.
#[tokio::test]
async fn test_no_candidates_no_rerank() {
    let (store, session) = session_with_query("...").await;
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(Vec::new(), Vec::new()));
    let (reranker, calls) = stub_reranker(RerankOutcome::Selected(Vec::new()));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("recall ok");
    assert_eq!(
        call_count(&calls),
        0,
        "no candidates means nothing to select from"
    );
    assert!(!has_recall(&store, session).await);
}

/// A reranker that stays pending until the test releases it, so a
/// selection is still running across the second recall.
struct LatchReranker {
    release: Arc<Notify>,
    calls: Arc<AtomicUsize>,
    outcome: RerankOutcome,
}

impl MemoryReranker for LatchReranker {
    fn rerank(&self, _q: &str, _c: &[MemoryRankHit], _limit: usize) -> PFut<'_, RerankOutcome> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let release = Arc::clone(&self.release);
        let outcome = self.outcome.clone();
        Box::pin(async move {
            release.notified().await;
            outcome
        })
    }
}

/// A second recall in the same turn must not re-select the candidates a
/// running selection reserved; without the reservation both selections
/// append and the key is injected twice.
#[tokio::test]
async fn test_second_recall_skips_reserved() {
    let (store, session) = session_with_query("kettle whistle").await;
    // Seed an earlier assistant turn so this recall exercises the non-initial asynchronous path.
    store
        .append(new_event(session, assistant("prior response")))
        .await
        .expect("append assistant");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("tea-order", 0)],
        vec![body("tea-order")],
    ));
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let reranker: Arc<dyn MemoryReranker> = Arc::new(LatchReranker {
        release: Arc::clone(&release),
        calls: Arc::clone(&calls),
        outcome: RerankOutcome::Selected(vec!["tea-order".into()]),
    });
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("first recall ok");
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("second recall ok");
    release.notify_one();
    tasks.drain(Duration::from_secs(1)).await;
    assert_eq!(
        call_count(&calls),
        1,
        "reserved candidates are never re-selected"
    );
    let view = store.current_view(session).await.expect("view");
    let recalls: Vec<&Vec<String>> = view
        .events
        .iter()
        .filter_map(|e| match &e.event {
            SessionEvent::MemoryRecall { keys, .. } => Some(keys),
            _ => None,
        })
        .collect();
    assert_eq!(recalls.len(), 1, "one selection appends one recall");
    assert_eq!(recalls[0], &vec!["tea-order".to_string()]);
}

/// A successful memory write or read marks its key as already seen; a failed
/// read or an unfinished call without result does not, because the model
/// never received its text.
#[test]
fn test_session_written_keys() {
    let s = SessionId::new();
    let ids = ids(8);
    let events = vec![
        ev(
            s,
            ids[0],
            SessionEvent::ToolCall {
                call_id: "a".into(),
                tool: "save_memory".into(),
                input: json!({ "key": "written" }),
            },
        ),
        ev(
            s,
            ids[1],
            SessionEvent::ToolResult {
                call_id: "a".into(),
                output: json!({ "ok": true }),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        ),
        ev(
            s,
            ids[2],
            SessionEvent::ToolCall {
                call_id: "b".into(),
                tool: "show_memory".into(),
                input: json!({ "key": "missing" }),
            },
        ),
        ev(
            s,
            ids[3],
            SessionEvent::ToolResult {
                call_id: "b".into(),
                output: json!({ "error": "not found" }),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        ),
        ev(
            s,
            ids[4],
            SessionEvent::ToolCall {
                call_id: "c".into(),
                tool: "memory_write".into(),
                input: json!({ "key": "future" }),
            },
        ),
        ev(
            s,
            ids[5],
            SessionEvent::ToolResult {
                call_id: "c".into(),
                output: json!({ "ok": true }),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        ),
        ev(
            s,
            ids[6],
            SessionEvent::ToolCall {
                call_id: "d".into(),
                tool: "show_memory".into(),
                input: json!({ "key": "unanswered" }),
            },
        ),
    ];
    let keys = session_written_keys(&events);
    assert!(keys.contains("written"));
    assert!(keys.contains("future"), "future tool names count too");
    assert!(!keys.contains("missing"), "a failed read saw nothing");
    assert!(
        !keys.contains("unanswered"),
        "an unfinished call without result saw nothing"
    );
}

/// After compaction the summary's words join the query, so the recall is
/// about the folded work rather than the last sentence the user typed.
#[tokio::test]
async fn test_recall_after_compaction_summary() {
    let (store, session) = session_with_query("continue").await;
    store
        .append(new_event(
            session,
            SessionEvent::Summary {
                text: "Summary of work:\n- crates/houyicoder-core/src/nightly_prune.rs".into(),
            },
        ))
        .await
        .expect("append summary");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("nightly_prune", 3)],
        vec![body("nightly_prune")],
    ));
    recall_after_compaction(
        &store,
        Some(&provider),
        None,
        &RecallTasks::default(),
        &MemoryGates::new(true, true),
        session,
    )
    .await
    .expect("recall after compaction");
    assert!(
        has_recall(&store, session).await,
        "the summary-seeded recall lands"
    );

    // Also test structured Todo snapshot section parsing.
    let (store_todo, session_todo) = session_with_query("continue").await;
    store_todo
        .append(new_event(
            session_todo,
            SessionEvent::Summary {
                text: "--- derived-from-log (authoritative) ---\nTodo snapshot:\n- [in_progress] implement_feature_x\n- [completed] setup_env\n".into(),
            },
        ))
        .await
        .expect("append todo summary");
    let provider_todo: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("feature_x", 3)],
        vec![body("feature_x")],
    ));
    recall_after_compaction(
        &store_todo,
        Some(&provider_todo),
        None,
        &RecallTasks::default(),
        &MemoryGates::new(true, true),
        session_todo,
    )
    .await
    .expect("recall after todo compaction");
    assert!(
        has_recall(&store_todo, session_todo).await,
        "todo section extracted keywords"
    );
}

/// Keys from the turn's own recall events between the newest user input and
/// the newest compaction boundary are the reuse set, minus excluded keys.
#[test]
fn test_turn_recall_window() {
    let s = SessionId::new();
    let ids = ids(7);
    let events = vec![
        ev(s, ids[0], user("old")),
        ev(s, ids[1], recall(&["old-key"])),
        ev(s, ids[2], user("current")),
        ev(s, ids[3], recall(&["alpha", "beta"])),
        ev(s, ids[4], failure_recall(&["lesson"])),
        ev(s, ids[5], compaction_boundary()),
        ev(s, ids[6], recall(&["after"])),
    ];
    let excluded: HashSet<String> = ["beta".to_string()].into_iter().collect();
    assert_eq!(
        turn_recall_keys(&events, &excluded),
        Some(vec!["alpha".to_string()])
    );
    let all_excluded: HashSet<String> = ["alpha".to_string(), "beta".to_string()]
        .into_iter()
        .collect();
    assert_eq!(turn_recall_keys(&events, &all_excluded), None);
    let no_recall = vec![
        ev(s, ids[0], user("current")),
        ev(s, ids[1], compaction_boundary()),
    ];
    assert_eq!(turn_recall_keys(&no_recall, &HashSet::new()), None);
}

/// After compaction the keys recalled earlier in the turn are injected again
/// with no semantic selection call.
#[tokio::test]
async fn test_compaction_reuses_recall() {
    let (store, session) = session_with_query("continue").await;
    store
        .append(new_event(session, recall(&["alpha"])))
        .await
        .expect("append recall");
    store
        .append(new_event(session, compaction_boundary()))
        .await
        .expect("append boundary");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("alpha", 3)],
        vec![body("alpha")],
    ));
    let (reranker, calls) = stub_reranker(RerankOutcome::Selected(Vec::new()));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    recall_after_compaction(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
    )
    .await
    .expect("recall after compaction");
    assert_eq!(call_count(&calls), 0, "reuse never calls the reranker");
    let view = store.current_view(session).await.expect("view");
    let recalls: Vec<&Vec<String>> = view
        .events
        .iter()
        .filter_map(|e| match &e.event {
            SessionEvent::MemoryRecall { keys, .. } => Some(keys),
            _ => None,
        })
        .collect();
    assert_eq!(
        recalls.len(),
        2,
        "one reused recall lands after the boundary"
    );
    assert_eq!(recalls[1], &vec!["alpha".to_string()]);
    let duration = view.events.iter().rev().find_map(|e| match &e.event {
        SessionEvent::MemoryRecall { duration_ms, .. } => Some(*duration_ms),
        _ => None,
    });
    assert!(
        matches!(duration, Some(Some(_))),
        "the reused recall carries its measured time: {duration:?}"
    );
}

/// A new user input after the compaction still makes the turn recall rerank.
#[tokio::test]
async fn test_new_input_reranks() {
    let (store, session) = session_with_query("old task").await;
    store
        .append(new_event(session, recall(&["alpha"])))
        .await
        .expect("append recall");
    store
        .append(new_event(session, compaction_boundary()))
        .await
        .expect("append boundary");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("alpha", 3), hit("beta", 0)],
        vec![body("alpha"), body("beta")],
    ));
    let (reranker, calls) = stub_reranker(RerankOutcome::Selected(vec!["beta".into()]));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    recall_after_compaction(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
    )
    .await
    .expect("reuse recall");
    assert_eq!(call_count(&calls), 0, "the turn recall is reused");
    store
        .append(new_event(session, user("new task")))
        .await
        .expect("append user");
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        None,
    )
    .await
    .expect("turn recall");
    tasks.drain(Duration::from_secs(1)).await;
    assert_eq!(call_count(&calls), 1, "a new user input reranks");
    let view = store.current_view(session).await.expect("view");
    let last = view
        .events
        .iter()
        .rev()
        .find_map(|e| match &e.event {
            SessionEvent::MemoryRecall { keys, .. } => Some(keys.clone()),
            _ => None,
        })
        .expect("recall event");
    assert_eq!(last, vec!["beta".to_string()]);
}

/// Keys this session archived or deleted are not reused.
#[test]
fn test_removed_keys_excluded() {
    let s = SessionId::new();
    let ids = ids(4);
    let events = vec![
        ev(
            s,
            ids[0],
            SessionEvent::ToolCall {
                call_id: "a".into(),
                tool: "memory_archive".into(),
                input: json!({ "key": "gone" }),
            },
        ),
        ev(
            s,
            ids[1],
            SessionEvent::ToolResult {
                call_id: "a".into(),
                output: json!({ "ok": true }),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        ),
        ev(
            s,
            ids[2],
            SessionEvent::ToolCall {
                call_id: "b".into(),
                tool: "memory_delete".into(),
                input: json!({ "key": "other" }),
            },
        ),
        ev(
            s,
            ids[3],
            SessionEvent::ToolResult {
                call_id: "b".into(),
                output: json!({ "error": "not found" }),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    let excluded = session_removed_keys(&events);
    assert!(
        excluded.contains("gone"),
        "a successful archive excludes its key"
    );
    assert!(
        !excluded.contains("other"),
        "a failed delete does not exclude its key"
    );
}

/// Reuse keeps the turn's own keys and skips written, removed, and failure
/// lesson keys.
#[tokio::test]
async fn test_reuse_skips_excluded() {
    let (store, session) = session_with_query("continue").await;
    store
        .append(new_event(
            session,
            recall(&["alpha", "written", "gone", "reserved"]),
        ))
        .await
        .expect("append recall");
    for (tool, key) in [("memory_write", "written"), ("memory_archive", "gone")] {
        store
            .append(new_event(
                session,
                SessionEvent::ToolCall {
                    call_id: tool.into(),
                    tool: tool.into(),
                    input: json!({ "key": key }),
                },
            ))
            .await
            .expect("append tool call");
        store
            .append(new_event(
                session,
                SessionEvent::ToolResult {
                    call_id: tool.into(),
                    output: json!({ "ok": true }),
                    duration_ms: 0,
                    started_at_ms: None,
                    diff: None,
                },
            ))
            .await
            .expect("append tool result");
    }
    store
        .append(new_event(session, failure_recall(&["lesson"])))
        .await
        .expect("append failure recall");
    store
        .append(new_event(session, compaction_boundary()))
        .await
        .expect("append boundary");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![
            hit("alpha", 3),
            hit("written", 3),
            hit("gone", 3),
            hit("reserved", 3),
            hit("lesson", 3),
        ],
        vec![
            body("alpha"),
            body("written"),
            body("gone"),
            body("reserved"),
            body("lesson"),
        ],
    ));
    let (reranker, calls) = stub_reranker(RerankOutcome::Selected(Vec::new()));
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    tasks.track(
        tokio::spawn(pending::<()>()),
        session,
        ["reserved".to_string()].into_iter().collect(),
    );
    recall_after_compaction(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
    )
    .await
    .expect("reuse recall");
    assert_eq!(call_count(&calls), 0, "reuse never calls the reranker");
    let view = store.current_view(session).await.expect("view");
    let last = view
        .events
        .iter()
        .rev()
        .find_map(|e| match &e.event {
            SessionEvent::MemoryRecall { keys, .. } => Some(keys.clone()),
            _ => None,
        })
        .expect("recall event");
    assert_eq!(
        last,
        vec!["alpha".to_string()],
        "only the unreserved turn key is reused"
    );
}

/// Reuse stops when the session already carries the memory byte cap.
#[tokio::test]
async fn test_reuse_respects_byte_cap() {
    let (store, session) = session_with_query("continue").await;
    let big = "x".repeat(60 * 1024 + 100);
    store
        .append(new_event(
            session,
            SessionEvent::MemoryRecall {
                text: big.clone(),
                keys: vec!["big".into()],
                bytes: big.len() as u32,
                duration_ms: None,
                origin: Some(MemoryRecallOrigin::Turn),
            },
        ))
        .await
        .expect("append big recall");
    store
        .append(new_event(session, recall(&["alpha"])))
        .await
        .expect("append recall");
    store
        .append(new_event(session, compaction_boundary()))
        .await
        .expect("append boundary");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("alpha", 3)],
        vec![body("alpha")],
    ));
    let gates = MemoryGates::new(true, false);
    recall_after_compaction(
        &store,
        Some(&provider),
        None,
        &RecallTasks::default(),
        &gates,
        session,
    )
    .await
    .expect("capped recall");
    let view = store.current_view(session).await.expect("view");
    let count = view
        .events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::MemoryRecall { .. }))
        .count();
    assert_eq!(count, 2, "the capped reuse appends no recall");
}

/// A turn whose recall keys are all excluded still falls back to summary
/// keywords.
#[tokio::test]
async fn test_all_excluded_falls_back() {
    let (store, session) = session_with_query("continue").await;
    store
        .append(new_event(session, recall(&["written"])))
        .await
        .expect("append recall");
    store
        .append(new_event(
            session,
            SessionEvent::ToolCall {
                call_id: "write".into(),
                tool: "memory_write".into(),
                input: json!({ "key": "written" }),
            },
        ))
        .await
        .expect("append tool call");
    store
        .append(new_event(
            session,
            SessionEvent::ToolResult {
                call_id: "write".into(),
                output: json!({ "ok": true }),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        ))
        .await
        .expect("append tool result");
    store
        .append(new_event(session, compaction_boundary()))
        .await
        .expect("append boundary");
    store
        .append(new_event(
            session,
            SessionEvent::Summary {
                text: "Summary of work:\n- crates/houyicoder-core/src/nightly_prune.rs".into(),
            },
        ))
        .await
        .expect("append summary");
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("nightly_prune", 3)],
        vec![body("nightly_prune")],
    ));
    let gates = MemoryGates::new(true, false);
    recall_after_compaction(
        &store,
        Some(&provider),
        None,
        &RecallTasks::default(),
        &gates,
        session,
    )
    .await
    .expect("fallback recall");
    let view = store.current_view(session).await.expect("view");
    let last = view
        .events
        .iter()
        .rev()
        .find_map(|e| match &e.event {
            SessionEvent::MemoryRecall { keys, .. } => Some(keys.clone()),
            _ => None,
        })
        .expect("recall event");
    assert_eq!(last, vec!["nightly_prune".to_string()]);
}

/// Cancelling an initial turn aborts synchronous semantic selection immediately
/// without appending a recall event.
#[tokio::test]
async fn test_initial_cancel_aborts_sync() {
    let (store, session) = session_with_query("kettle whistle").await;
    let provider: Arc<dyn MemoryProvider> = Arc::new(StubProvider::new(
        vec![hit("tea-order", 0)],
        vec![body("tea-order")],
    ));
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let reranker: Arc<dyn MemoryReranker> = Arc::new(LatchReranker {
        release,
        calls: Arc::clone(&calls),
        outcome: RerankOutcome::Selected(vec!["tea-order".into()]),
    });
    let gates = MemoryGates::new(true, false);
    let tasks = RecallTasks::default();
    let token = CancellationToken::new();
    token.cancel();
    super::recall(
        &store,
        Some(&provider),
        Some(&reranker),
        &tasks,
        &gates,
        session,
        Some(&token),
    )
    .await
    .expect("cancelled recall returns cleanly");
    assert_eq!(call_count(&calls), 0, "pre-cancelled token skips waiting");
    assert!(!has_recall(&store, session).await);
}
