//! Index rendering: one heading per type, and scope priority deciding what fits.

use super::*;
use crate::agent::RunnerConfig;
use houyicoder_api::agent_event::MemoryOperation;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::provider::stream_from_response;
use houyicoder_async::{PFut, PStream};
use houyicoder_context::{MemoryEntry, MemoryOrigin, MemoryScope, MemoryType};
use houyicoder_memory::{InMemoryBackend, MarkdownMemoryProvider};
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, LlmEvent, ModelCapabilities, OutputItem, ProviderError,
    Usage,
};
use houyicoder_session::SessionStore;
use std::env::temp_dir;
use std::fs::{FileTimes, OpenOptions, create_dir_all, remove_dir_all, write};
use std::path::Path;
use std::path::PathBuf;
use std::process::id;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;
use tokio::time::sleep;

fn summary(key: &str, source: MemoryType, scope: MemoryScope) -> MemorySummary {
    MemorySummary::new(key, "one line", source, scope, 0)
}

/// One type heading per group, however many scopes carry that type.
#[test]
fn test_index_heading_once() {
    let rows = vec![
        summary("a", MemoryType::Feedback, MemoryScope::User),
        summary("b", MemoryType::Feedback, MemoryScope::Project),
        summary("c", MemoryType::Feedback, MemoryScope::Auto),
    ];
    let text = render_index(&rows);
    assert_eq!(text.matches("### feedback").count(), 1);
    assert_eq!(
        text.lines().filter(|line| line.starts_with("- ")).count(),
        3
    );
}

/// Scope priority decides what fits, so a preference the user wrote is not
/// starved by a large automatic set.
#[test]
fn test_index_user_rows_first() {
    let mut rows = vec![summary("user-row", MemoryType::Feedback, MemoryScope::User)];
    let long = "x".repeat(200);
    for i in 0..40 {
        rows.push(MemorySummary::new(
            format!("auto-{i}"),
            long.clone(),
            MemoryType::Feedback,
            MemoryScope::Auto,
            0,
        ));
    }
    let text = render_index(&rows);
    assert!(
        text.contains("user-row"),
        "the user row survives the budget"
    );
}

/// The budget stops the tail: a store whose rows exceed it yields fewer rows
/// than it holds.
#[test]
fn test_index_stops_at_budget() {
    let long = "x".repeat(200);
    let rows: Vec<MemorySummary> = (0..120)
        .map(|i| {
            MemorySummary::new(
                format!("k-{i}"),
                long.clone(),
                MemoryType::Feedback,
                MemoryScope::Auto,
                0,
            )
        })
        .collect();
    let text = render_index(&rows);
    let count = text.lines().filter(|line| line.starts_with("- ")).count();
    assert!(count < rows.len(), "the budget stops the tail: {count}");
    assert!(count > 0, "some rows still fit");
}

/// Every index row carries its scope tag beside the type group so a reader
/// can pass the storage scope directly to memory_read. A type label such as
/// user or project shares words with the scope vocabulary, so it cannot
/// stand in for the scope even when the key is unique.
#[test]
fn test_index_rows_show_scope() {
    let rows = vec![
        summary("shared-rule", MemoryType::Feedback, MemoryScope::User),
        summary("shared-rule", MemoryType::Feedback, MemoryScope::Auto),
        MemorySummary::new("empty-desc", "", MemoryType::Feedback, MemoryScope::User, 0),
        MemorySummary::new("empty-desc", "", MemoryType::Feedback, MemoryScope::Auto, 0),
        summary("unique-rule", MemoryType::Feedback, MemoryScope::Project),
    ];
    let text = render_index(&rows);
    assert!(
        text.contains("- shared-rule: one line [scope: user]"),
        "got:\n{text}"
    );
    assert!(
        text.contains("- shared-rule: one line [scope: auto]"),
        "got:\n{text}"
    );
    assert!(text.contains("- empty-desc: [scope: user]"), "got:\n{text}");
    assert!(
        text.contains("- unique-rule: one line [scope: project]"),
        "unique keys name their scope too:\n{text}"
    );
    assert_eq!(
        text.matches("[scope: ").count(),
        rows.len(),
        "every row carries one scope tag:\n{text}"
    );
}

fn temp_roots(tag: &str) -> (PathBuf, Arc<MarkdownMemoryProvider>) {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = temp_dir().join(format!("core-mem-{tag}-{seq}-{}", id()));
    let user = root.join("user");
    let project = root.join("project");
    let auto = root.join("auto");
    for d in [&user, &project, &auto] {
        create_dir_all(d).expect("mkdir");
    }
    let provider = Arc::new(MarkdownMemoryProvider::new_multi(vec![user, project, auto]));
    (root, provider)
}

#[test]
fn test_active_rules_order() {
    let (root, provider) = temp_roots("active-rules");
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store,
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(true, true),
        None,
        None,
    );

    // Cold project feedback (0 violations, 0 hits, 1 occurrence) stays in the
    // compact index instead of consuming an active rule card.
    provider
        .write_in_scope(
            MemoryEntry::new("cold-proj", "Cold project note.", MemoryType::Feedback),
            MemoryScope::Project,
            None,
        )
        .expect("cold");
    // Seen in two distinct sessions (occurrences = 2), 0 hits.
    provider
        .write_in_scope(
            MemoryEntry::new("twice-proj", "v1", MemoryType::Feedback)
                .with_origin(MemoryOrigin::Extractor),
            MemoryScope::Project,
            None,
        )
        .expect("v1");
    provider
        .write_in_scope(
            MemoryEntry::new("twice-proj", "Updated rule card.", MemoryType::Feedback)
                .with_origin(MemoryOrigin::Extractor),
            MemoryScope::Project,
            Some("sess-two"),
        )
        .expect("v2");
    // Frequently recalled (hits = 4) must outrank occurrences = 2.
    provider
        .write_in_scope(
            MemoryEntry::new("recalled-proj", "High recall rule.", MemoryType::Feedback),
            MemoryScope::Project,
            None,
        )
        .expect("recalled");
    for _ in 0..4 {
        provider.record_recall_hits(&["recalled-proj".to_string()], None);
    }
    // User feedback always qualifies.
    let long_latin = format!("User direct rule {} tailword", "part ".repeat(70));
    provider
        .write_in_scope(
            MemoryEntry::new("user-rule", long_latin, MemoryType::Feedback),
            MemoryScope::User,
            None,
        )
        .expect("user");

    let rules = runtime.format_active_rules().expect("active rules");
    assert!(!rules.contains("cold-proj"), "cold rule stays out: {rules}");
    assert!(rules.contains("- [recalled-proj] High recall rule."));
    assert!(rules.contains("- [twice-proj] Updated rule card."));
    assert!(rules.contains("- [user-rule] User direct rule"));
    assert!(
        !rules.contains("tailword"),
        "long rule card is truncated at word boundary"
    );
    let recall_pos = rules.find("recalled-proj").expect("recalled pos");
    let twice_pos = rules.find("twice-proj").expect("twice pos");
    assert!(
        recall_pos < twice_pos,
        "recall_hits outranks occurrences when violations tie:\n{rules}"
    );
    drop(remove_dir_all(&root));
}

#[tokio::test]
async fn test_gate_off_skips_reconcile() {
    let (root, provider) = temp_roots("gate-off");
    provider
        .write_in_scope(
            MemoryEntry::new("hot-auto", "Auto rule.", MemoryType::Feedback),
            MemoryScope::Auto,
            None,
        )
        .expect("seed auto");
    provider.record_gate_violation("hot-auto");
    provider.record_gate_violation("hot-auto");

    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store,
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(false, false),
        None,
        None,
    );
    runtime
        .fire_background::<fn() -> RewardSnapshot>(SessionId::new(), None)
        .await;
    runtime.join_background(Duration::from_secs(1)).await;

    assert!(
        root.join("auto").join("hot-auto.md").is_file(),
        "disabled auto_memory gate must never move files in background"
    );
    assert!(!root.join("project").join("hot-auto.md").exists());
    drop(remove_dir_all(&root));
}

/// Background scope promotion and primary-agent saves keep the active-rules
/// snapshot frozen until an explicit clear so ordinary turns and compaction
/// preserve their prompt cache prefix.
#[tokio::test]
async fn test_reconcile_keeps_rules_frozen() {
    let (root, provider) = temp_roots("active-inval");
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store,
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(true, true),
        None,
        None,
    );
    // Cache the initial empty active rules
    assert!(runtime.format_active_rules().is_none());

    // Add an auto feedback entry and give it 2 violations so it promotes to Project
    provider
        .write_in_scope(
            MemoryEntry::new("hot-rule", "Must format clean.", MemoryType::Feedback),
            MemoryScope::Auto,
            None,
        )
        .expect("seed auto");
    provider.record_gate_violation("hot-rule");
    provider.record_gate_violation("hot-rule");

    runtime
        .fire_background::<fn() -> RewardSnapshot>(SessionId::new(), None)
        .await;
    runtime.join_background(Duration::from_secs(1)).await;

    // Background reconcile keeps the session snapshot frozen until clear.
    assert!(
        runtime.format_active_rules().is_none(),
        "promoted rule must wait for clear instead of breaking the prompt prefix"
    );
    runtime.before_clear(SessionId::new()).await;
    let rules = runtime
        .format_active_rules()
        .expect("active rules must be populated after clear");
    assert!(
        rules.contains("- [hot-rule] Must format clean."),
        "promoted rule appears after clear boundary:\n{rules}"
    );

    // Primary recorder: neither auto nor explicit-scope saves break the frozen
    // snapshot mid-session; both surface after a clear boundary.
    let mut primary_runtime = MemoryRuntime::from_parts(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(true, true),
        None,
        None,
    );
    let recorder = primary_runtime.install_primary_recorder();
    let before = primary_runtime
        .format_active_rules()
        .expect("seeded active rules");
    provider
        .write_in_scope(
            MemoryEntry::new("fresh-user-rule", "Direct user rule.", MemoryType::Feedback),
            MemoryScope::User,
            None,
        )
        .expect("seed user rule");
    recorder.record("auto-note", MemoryOperation::Created, MemoryScope::Auto);
    primary_runtime.drain_primary_changes();
    assert_eq!(
        primary_runtime.format_active_rules().as_deref(),
        Some(before.as_str()),
        "ordinary auto saves keep the prompt snapshot stable"
    );
    recorder.record(
        "fresh-user-rule",
        MemoryOperation::Created,
        MemoryScope::User,
    );
    primary_runtime.drain_primary_changes();
    assert_eq!(
        primary_runtime.format_active_rules().as_deref(),
        Some(before.as_str()),
        "explicit-scope primary saves also keep the prompt snapshot stable mid-session"
    );
    primary_runtime.before_clear(SessionId::new()).await;
    let refreshed = primary_runtime
        .format_active_rules()
        .expect("refreshed active rules after clear");
    assert!(
        refreshed.contains("- [fresh-user-rule] Direct user rule."),
        "explicit-scope primary saves appear after clear:\n{refreshed}"
    );
    drop(remove_dir_all(&root));
}

#[test]
fn test_runtime_archived_flow() {
    let (root, provider) = temp_roots("runtime-archive");
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store,
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(true, true),
        None,
        None,
    );
    provider
        .write_in_scope(
            MemoryEntry::new("arc-k", "Arc body.", MemoryType::Project),
            MemoryScope::Auto,
            None,
        )
        .expect("seed");
    provider
        .archive_memory("arc-k", MemoryScope::Auto, MemoryOrigin::User)
        .expect("archive");

    assert_eq!(runtime.list_archived().len(), 1);
    assert_eq!(
        runtime.show("arc-k").expect("show archived").content,
        "Arc body."
    );
    runtime.restore("arc-k", "auto").expect("restore");
    assert!(runtime.list_archived().is_empty());
    assert_eq!(runtime.list().len(), 1);

    provider
        .archive_memory("arc-k", MemoryScope::Auto, MemoryOrigin::User)
        .expect("re-archive");
    runtime.forget("arc-k", "auto").expect("forget archived");
    assert!(runtime.list_archived().is_empty());
    drop(remove_dir_all(&root));
}

#[test]
fn test_restore_searches_scopes() {
    let (root, provider) = temp_roots("restore-scope");
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store,
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(true, true),
        None,
        None,
    );
    provider
        .write_in_scope(
            MemoryEntry::new("proj-arc", "Project arc body.", MemoryType::Project),
            MemoryScope::Project,
            None,
        )
        .expect("seed project memory");
    provider
        .archive_memory("proj-arc", MemoryScope::Project, MemoryOrigin::User)
        .expect("archive into project");

    assert_eq!(runtime.list_archived().len(), 1);
    // Passing empty scope string must probe all scopes and find it in Project
    runtime
        .restore("proj-arc", "")
        .expect("restore without scope");
    assert!(runtime.list_archived().is_empty());
    assert_eq!(runtime.list().len(), 1);
    drop(remove_dir_all(&root));
}

/// The merge the dream fork's scripted provider emits: a consolidation of
/// two records into one.
fn dream_merge_response() -> CompletionResponse {
    CompletionResponse {
        output: vec![
            OutputItem::Text {
                text: "Consolidating two lessons into one.".into(),
            },
            OutputItem::ToolCall {
                id: "dream-merge".into(),
                name: "memory_write".into(),
                input: serde_json::json!({
                    "key": "merged-lesson",
                    "description": "The consolidated lesson",
                    "type": "feedback",
                    "content": "Both lessons agree on one rule with an absolute date.",
                    "replaces": ["lesson-a", "lesson-b"]
                }),
            },
        ],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }
}

fn dream_done_response() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    }
}

/// The dream fork's scripted provider: the first call emits the merge,
/// later calls finish the pass so the run ends within max turns.
struct DreamMergeProvider {
    calls: AtomicUsize,
}

impl ModelProvider for DreamMergeProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async { Ok(dream_merge_response()) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let seen = self.calls.fetch_add(1, Ordering::Relaxed);
        let response = if seen == 0 {
            dream_merge_response()
        } else {
            dream_done_response()
        };
        stream_from_response(response)
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A provider whose call flag a test reads to prove whether the dream fork
/// ever started.
struct ProbeProvider {
    called: AtomicBool,
}

impl ModelProvider for ProbeProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.called.store(true, Ordering::Relaxed);
        Box::pin(async { Ok(dream_done_response()) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.called.store(true, Ordering::Relaxed);
        stream_from_response(dream_done_response())
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// Stamp a consolidation lock a day old so the base dream gate opens.
fn stamp_stale_lock(root: &Path) {
    let lock = root.join("auto").join(".consolidate-lock");
    write(&lock, "stale").expect("write lock");
    let day_old = UNIX_EPOCH + Duration::from_secs(1);
    let times = FileTimes::new().set_modified(day_old);
    if let Ok(file) = OpenOptions::new().write(true).open(&lock) {
        drop(file.set_times(times));
    }
}

/// A dream merge produces promotion evidence only the post-dream reconcile
/// sees: two one-count records merge into an entry holding two, and the
/// same background batch promotes it. The pre-dream reconcile order left
/// such an entry in auto until the next turn's pipeline.
#[tokio::test]
async fn test_reconcile_runs_after_dream() {
    let (root, provider) = temp_roots("dream-promote");
    for key in ["lesson-a", "lesson-b"] {
        provider
            .write_in_scope(
                MemoryEntry::new(key, "One lesson.", MemoryType::Feedback)
                    .with_origin(MemoryOrigin::Extractor),
                MemoryScope::Auto,
                Some("sess-seed"),
            )
            .expect("seed lesson");
    }
    // The base gate needs five fresh records since the lock time.
    for i in 0..5 {
        provider
            .write_in_scope(
                MemoryEntry::new(format!("filler-{i}"), "filler.", MemoryType::Project),
                MemoryScope::Auto,
                None,
            )
            .expect("seed filler");
    }
    stamp_stale_lock(&root);

    let dream_memory = Arc::clone(&provider) as Arc<dyn MemoryProvider>;
    let ephemeral: Arc<dyn SessionLog> =
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let cwd = temp_dir().join(format!("dream-promote-{}", id()));
    create_dir_all(&cwd).expect("mkdir");
    let dream = Arc::new(DreamRunner::new(
        ephemeral,
        Arc::new(DreamMergeProvider {
            calls: AtomicUsize::new(0),
        }),
        dream_memory,
        cwd,
        RunnerConfig::default(),
    ));

    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store,
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(true, true),
        None,
        Some(dream),
    );
    runtime
        .fire_background::<fn() -> RewardSnapshot>(SessionId::new(), None)
        .await;
    runtime.join_background(Duration::from_secs(5)).await;

    assert!(
        root.join("project").join("merged-lesson.md").is_file(),
        "the merge's inherited count promotes the entry in the same batch"
    );
    drop(remove_dir_all(&root));
}

/// The dream gate no longer opens on total-store size alone. A store past
/// the old size threshold whose records all predate a two-hour lock holds
/// zero fresh records and passes no time gate, yet the store is large: a
/// dream is installed whose provider panics when called, and the pipeline
/// drains without a panic because the fork never started.
#[tokio::test]
async fn test_watermark_gate_removed() {
    let (root, provider) = temp_roots("watermark");
    // The size the removed branch used to trigger on.
    for i in 0..130 {
        provider
            .write_in_scope(
                MemoryEntry::new(format!("filler-{i}"), "filler.", MemoryType::Project),
                MemoryScope::Auto,
                None,
            )
            .expect("fill");
    }
    // Every record predates the lock, so the fresh-count gates see zero.
    let lock = root.join("auto").join(".consolidate-lock");
    write(&lock, "two hours ago").expect("write lock");
    let two_hours = UNIX_EPOCH + Duration::from_secs(now_secs() - 2 * 3600);
    let times = FileTimes::new().set_modified(two_hours);
    if let Ok(file) = OpenOptions::new().write(true).open(&lock) {
        drop(file.set_times(times));
    }
    for i in 0..130 {
        let path = root.join("auto").join(format!("filler-{i}.md"));
        if let Ok(file) = OpenOptions::new().write(true).open(&path) {
            drop(file.set_times(times));
        }
    }

    let dream_memory = Arc::clone(&provider) as Arc<dyn MemoryProvider>;
    let ephemeral: Arc<dyn SessionLog> =
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let cwd = temp_dir().join(format!("watermark-{}", id()));
    create_dir_all(&cwd).expect("mkdir");
    let probe = Arc::new(ProbeProvider {
        called: AtomicBool::new(false),
    });
    let dream = Arc::new(DreamRunner::new(
        ephemeral,
        Arc::clone(&probe) as Arc<dyn ModelProvider>,
        dream_memory,
        cwd,
        RunnerConfig::default(),
    ));

    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store,
        Some(Arc::clone(&provider) as Arc<dyn MemoryProvider>),
        MemoryGates::new(true, true),
        None,
        Some(dream),
    );
    runtime
        .fire_background::<fn() -> RewardSnapshot>(SessionId::new(), None)
        .await;
    runtime.join_background(Duration::from_secs(2)).await;
    assert!(
        !probe.called.load(Ordering::Relaxed),
        "the dream fork never starts on a large store with no trigger"
    );
    assert!(
        root.join("auto").join("filler-0.md").is_file(),
        "a large store with no evidence stays untouched"
    );
    drop(remove_dir_all(&root));
}

/// A pipeline task that outlives the shutdown budget is aborted and
/// confirmed ended, so the join returns within the budget rather than
/// waiting for the task's own completion.
#[tokio::test]
async fn test_pipeline_abort_on_shutdown() {
    let runtime = MemoryRuntime::from_parts(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        None,
        MemoryGates::new(true, true),
        None,
        None,
    );
    // Inject a task that sleeps well past the shutdown budget.
    runtime
        .background_pipeline
        .lock()
        .expect("pipeline")
        .push(tokio::spawn(async {
            sleep(Duration::from_secs(10)).await;
        }));
    let start = Instant::now();
    runtime.join_background(Duration::from_millis(200)).await;
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(400),
        "join_background took {elapsed:?}, expected under 400ms with abort"
    );
}
