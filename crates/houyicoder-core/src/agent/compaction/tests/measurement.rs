//! Compaction prompt stability, boundary tokens, and verbatim tail tests.

use std::any::Any;
use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all, write};
use std::future::pending;
use std::path::PathBuf;
use std::process::id;
use std::sync::Arc;
use std::time::Duration;

use houyicoder_api::memory::MemoryProvider;
use houyicoder_api::tool::Tool;
use houyicoder_async::PFut;
use houyicoder_context::{
    CheckpointManifest, CompactionOrigin, Disposition, EventId, MemoryEntry, MemoryOrigin,
    MemoryScope, MemoryType, SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_memory::{InMemoryBackend, MarkdownMemoryProvider};
use houyicoder_protocol::frontend::status::OccupancySource;
use houyicoder_protocol::llm::ToolDef;
use houyicoder_session::SessionStore;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::agent::MemoryRuntime;
use crate::agent::RunError;
use crate::agent::Runner;
use crate::agent::compaction::manifest::{
    CompressPolicy, SummarizeError, Summarizer, SummaryOutcome, build_manifest,
};
use crate::agent::runner_config::RunnerConfig;
use crate::agent::status::OccupancyState;
use crate::agent::tool_runtime::registry::{ToolRegistry, ToolSource};
use houyicoder_provider::FakeProvider;

struct FixedSummary;

impl Summarizer for FixedSummary {
    fn summarize<'a>(
        &'a self,
        _events: &'a [SessionLogEntry],
        _custom_instructions: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>> {
        Box::pin(async {
            Ok(SummaryOutcome {
                text: "canned summary".to_string(),
                spend: None,
            })
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// One declared tool so the measured request carries a non-empty tool schema.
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

fn six_turn_session() -> (SessionId, Vec<SessionLogEntry>) {
    let session = SessionId::new();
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
    (session, events)
}

async fn store_with_events(events: &[SessionLogEntry]) -> Arc<SessionStore> {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    for event in events {
        store.append(event.clone()).await.unwrap();
    }
    store
}

fn production_runner(store: Arc<SessionStore>) -> Runner {
    runner_with_summarizer(store, Arc::new(FixedSummary))
}

fn runner_with_summarizer(store: Arc<SessionStore>, summarizer: Arc<dyn Summarizer>) -> Runner {
    let tools = ToolRegistry::new().with_source(Arc::new(OneToolSource));
    Runner::new(
        store,
        Arc::new(FakeProvider::text("canned summary")),
        tools,
        RunnerConfig {
            max_turns: 5,
            ..RunnerConfig::default()
        },
    )
    .with_summarizer(summarizer)
}

struct PendingSummary {
    started: Arc<Notify>,
}

impl Summarizer for PendingSummary {
    fn summarize<'a>(
        &'a self,
        _events: &'a [SessionLogEntry],
        _custom_instructions: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>> {
        Box::pin(async move {
            self.started.notify_one();
            pending::<()>().await;
            Ok(SummaryOutcome {
                text: "never finishes".to_string(),
                spend: None,
            })
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct CancellingSummary {
    cancel: CancellationToken,
}

impl Summarizer for CancellingSummary {
    fn summarize<'a>(
        &'a self,
        _events: &'a [SessionLogEntry],
        _custom_instructions: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>> {
        self.cancel.cancel();
        Box::pin(async {
            Ok(SummaryOutcome {
                text: "cancelled before boundary".to_string(),
                spend: None,
            })
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Tokens of the full request the tokenizer counts, matching the compaction
/// boundary's measurement path.
fn full_tokens(
    runner: &Runner,
    events: &[SessionLogEntry],
    manifest: Option<&CheckpointManifest>,
) -> u64 {
    let parts = runner.assembly_parts();
    let store = runner.store();
    let assembled =
        runner
            .context_builder
            .measure(events, manifest, Some(store.backend()), &parts.input());
    u64::from(assembled.measurement.token_count())
}

/// Provider measurements win over the local estimate for the pre-compaction
/// figure, and the post figure is the full assembled request.
#[tokio::test]
async fn test_boundary_prefers_measured_tokens() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let runner = production_runner(store.clone());
    runner.set_occupancy(OccupancyState {
        tokens: 900_000,
        source: OccupancySource::Measured,
    });
    let outcome = runner.compact(session).await.expect("compact runs");
    assert_eq!(outcome.pre_compact_tokens, 900_000);
    let view = store.current_view(session).await.expect("current view");
    let manifest = view.manifest.expect("manifest persisted");
    assert_eq!(
        outcome.post_compact_tokens,
        full_tokens(&runner, &events, Some(&manifest)),
        "the post figure is the full assembled request"
    );
    let boundary = store
        .replay(session)
        .await
        .expect("replay")
        .into_iter()
        .find_map(|entry| match entry.event {
            SessionEvent::CompactionBoundary {
                pre_tokens,
                post_tokens,
                origin,
                ..
            } => Some((pre_tokens, post_tokens, origin)),
            _ => None,
        })
        .expect("boundary recorded");
    assert_eq!(
        boundary,
        (
            900_000,
            outcome.post_compact_tokens,
            Some(CompactionOrigin::Manual)
        )
    );
}

/// Without a provider measurement, both boundary figures count the full
/// request: system prompt, tools, memory, and the selected transcript.
#[tokio::test]
async fn test_boundary_measures_full_context() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let runner = production_runner(store.clone());
    let expected_pre = full_tokens(&runner, &events, None);
    let outcome = runner.compact(session).await.expect("compact runs");
    assert_eq!(outcome.pre_compact_tokens, expected_pre);
    assert!(
        expected_pre > full_tokens(&runner, &events[1..2], None),
        "the pre figure includes the prompt and tools, not only the tail"
    );
    let view = store.current_view(session).await.expect("current view");
    let manifest = view.manifest.expect("manifest persisted");
    assert_eq!(
        outcome.post_compact_tokens,
        full_tokens(&runner, &events, Some(&manifest))
    );
}

struct PromptFixture {
    runner: Runner,
    memory: Arc<dyn MemoryProvider>,
    root: PathBuf,
    workspace: PathBuf,
    session: SessionId,
    events: Vec<SessionLogEntry>,
}

async fn prompt_fixture() -> PromptFixture {
    let tag = format!("compaction-prompt-{}-{}", id(), line!());
    let workspace = temp_dir().join(format!("{tag}-workspace"));
    let root = temp_dir().join(&tag);
    let user = root.join("user");
    let project = root.join("project");
    let auto = root.join("auto");
    for dir in [&workspace, &user, &project, &auto] {
        create_dir_all(dir).expect("mkdir");
    }
    write(
        workspace.join("AGENTS.md"),
        "# Project context\n\nFollow the project rules.",
    )
    .expect("write AGENTS.md");
    let memory: Arc<dyn MemoryProvider> =
        Arc::new(MarkdownMemoryProvider::new_multi(vec![user, project, auto]));
    let rule = MemoryEntry::new("rule-user", "User rule card.", MemoryType::Feedback);
    memory
        .write_in_scope(rule, MemoryScope::User, None)
        .expect("user rule");
    let proj = MemoryEntry::new("rule-proj", "v1", MemoryType::Feedback)
        .with_origin(MemoryOrigin::Extractor);
    memory
        .write_in_scope(proj, MemoryScope::Project, None)
        .expect("proj v1");
    let proj = MemoryEntry::new("rule-proj", "Project rule card.", MemoryType::Feedback)
        .with_origin(MemoryOrigin::Extractor);
    memory
        .write_in_scope(proj, MemoryScope::Project, Some("sess-two"))
        .expect("proj v2");
    let fact = MemoryEntry::new("fact-one", "One stored fact.", MemoryType::Project);
    memory
        .write_in_scope(fact, MemoryScope::Auto, None)
        .expect("fact");

    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let mut runtime = MemoryRuntime::new(store.clone());
    runtime.install_provider(memory.clone());
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("canned summary")),
        ToolRegistry::new(),
        RunnerConfig {
            max_turns: 5,
            ..RunnerConfig::default()
        },
    )
    .with_cwd(workspace.clone())
    .install_memory(runtime)
    .with_summarizer(Arc::new(FixedSummary));
    PromptFixture {
        runner,
        memory,
        root,
        workspace,
        session,
        events,
    }
}

/// A locally estimated occupancy is not a provider measurement, so the pre
/// figure falls back to the full assembled request.
#[tokio::test]
async fn test_idle_due_tracks_occupancy() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let runner = production_runner(store);
    assert!(
        !runner.idle_compaction_due(session),
        "no measured occupancy is not due"
    );
    runner.set_occupancy(OccupancyState {
        tokens: 10_000,
        source: OccupancySource::Measured,
    });
    assert!(
        !runner.idle_compaction_due(session),
        "below the economy threshold is not due"
    );
    runner.set_occupancy(OccupancyState {
        tokens: 130_000,
        source: OccupancySource::Measured,
    });
    assert!(
        runner.idle_compaction_due(session),
        "above the economy threshold is due"
    );
}

#[tokio::test]
async fn test_idle_compaction_records_boundary() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let runner = production_runner(store.clone());
    let outcome = runner
        .run_idle_compaction(session, CancellationToken::new())
        .await
        .expect("idle compaction runs");
    assert!(outcome.made_progress, "the idle pass folded older turns");
    let again = runner.compact(session).await.expect("manual compact runs");
    assert!(
        !again.made_progress,
        "a manual pass without new work reports no progress"
    );
    let boundaries: Vec<SessionEvent> = store
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.event)
        .filter(|event| matches!(event, SessionEvent::CompactionBoundary { .. }))
        .collect();
    assert_eq!(boundaries.len(), 1, "the idle pass wrote one boundary");
    assert!(
        matches!(
            boundaries[0],
            SessionEvent::CompactionBoundary {
                origin: Some(CompactionOrigin::Idle),
                ..
            }
        ),
        "the idle pass records its origin"
    );
}

#[tokio::test]
async fn test_idle_cancel_keeps_log() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let runner = production_runner(store.clone());
    let cancel = CancellationToken::new();
    cancel.cancel();
    let outcome = runner
        .run_idle_compaction(session, cancel)
        .await
        .expect("a cancelled pass returns an outcome");
    assert!(!outcome.made_progress);
    let has_boundary = store
        .replay(session)
        .await
        .unwrap()
        .iter()
        .any(|entry| matches!(entry.event, SessionEvent::CompactionBoundary { .. }));
    assert!(!has_boundary, "a cancelled pass writes no boundary");
}

#[tokio::test]
async fn test_idle_compaction_cancels_summary() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let started = Arc::new(Notify::new());
    let runner = Arc::new(runner_with_summarizer(
        store.clone(),
        Arc::new(PendingSummary {
            started: Arc::clone(&started),
        }),
    ));
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task_runner = Arc::clone(&runner);
    let task = tokio::spawn(async move { task_runner.run_idle_compaction(session, token).await });
    started.notified().await;
    cancel.cancel();
    let outcome = task.await.unwrap().expect("cancelled pass returns");
    assert!(!outcome.made_progress);
    let has_boundary = store
        .replay(session)
        .await
        .unwrap()
        .iter()
        .any(|entry| matches!(entry.event, SessionEvent::CompactionBoundary { .. }));
    assert!(!has_boundary, "cancelling the summary writes no boundary");
}

#[tokio::test]
async fn test_idle_abort_cancels_slot() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let started = Arc::new(Notify::new());
    let runner = Arc::new(runner_with_summarizer(
        store.clone(),
        Arc::new(PendingSummary {
            started: Arc::clone(&started),
        }),
    ));
    let task_runner = Arc::clone(&runner);
    let task = tokio::spawn(async move {
        task_runner
            .run_idle_compaction(session, CancellationToken::new())
            .await
    });
    started.notified().await;
    runner.abort();
    let outcome = timeout(Duration::from_secs(1), task)
        .await
        .expect("abort wakes the running idle compaction")
        .unwrap()
        .expect("cancelled pass returns");
    assert!(!outcome.made_progress);
    assert!(
        runner.cancel.lock().unwrap().is_none(),
        "the cancel slot clears after the pass exits"
    );
    let has_boundary = store
        .replay(session)
        .await
        .unwrap()
        .iter()
        .any(|entry| matches!(entry.event, SessionEvent::CompactionBoundary { .. }));
    assert!(!has_boundary, "aborting writes no boundary");
}

#[tokio::test]
async fn test_idle_cancel_skips_boundary() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let cancel = CancellationToken::new();
    let runner = runner_with_summarizer(
        store.clone(),
        Arc::new(CancellingSummary {
            cancel: cancel.clone(),
        }),
    );
    let outcome = runner
        .run_idle_compaction(session, cancel)
        .await
        .expect("cancelled pass returns");
    assert!(!outcome.made_progress);
    let has_boundary = store
        .replay(session)
        .await
        .unwrap()
        .iter()
        .any(|entry| matches!(entry.event, SessionEvent::CompactionBoundary { .. }));
    assert!(
        !has_boundary,
        "a cancel seen before the boundary skips the write"
    );
}

#[tokio::test]
async fn test_idle_compaction_returns_busy() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let runner = production_runner(store);
    let _drive = runner.begin_drive().expect("the test holds the drive slot");
    let result = runner
        .run_idle_compaction(session, CancellationToken::new())
        .await;
    assert!(matches!(result, Err(RunError::Busy)));
}

#[tokio::test]
async fn test_boundary_skips_estimated() {
    let (session, events) = six_turn_session();
    let store = store_with_events(&events).await;
    let runner = production_runner(store.clone());
    let expected_pre = full_tokens(&runner, &events, None);
    runner.set_occupancy(OccupancyState {
        tokens: 42_000,
        source: OccupancySource::Estimated,
    });
    let outcome = runner.compact(session).await.expect("compact runs");
    assert_eq!(outcome.pre_compact_tokens, expected_pre);
    assert_ne!(outcome.pre_compact_tokens, 42_000);
}

/// The frozen memory snapshots keep the system prompt byte-identical across
/// compaction even when a new memory lands and recall hits reorder rules.
#[tokio::test]
async fn test_prompt_frozen_across_compaction() {
    let fixture = prompt_fixture().await;
    let parts = fixture.runner.assembly_parts();
    let backend = fixture.runner.store();
    let before = fixture.runner.context_builder.measure(
        &fixture.events,
        None,
        Some(backend.backend()),
        &parts.input(),
    );
    let hash_before = fixture.runner.context_builder.prompt_hash().expect("hash");
    let system = before.system.clone();
    assert!(system.contains("# Project context"), "{system}");
    assert!(system.contains("rule-user"), "{system}");
    assert!(system.contains("fact-one"), "{system}");

    let late = MemoryEntry::new(
        "late-memory",
        "Written after the first assembly.",
        MemoryType::Project,
    );
    fixture
        .memory
        .write_in_scope(late, MemoryScope::Auto, None)
        .expect("late write");
    for _ in 0..4 {
        fixture
            .memory
            .record_recall_hits(&["rule-proj".to_string()], None);
    }

    let outcome = fixture
        .runner
        .compact(fixture.session)
        .await
        .expect("compact runs");
    assert!(outcome.made_progress, "compaction folded earlier turns");

    let parts = fixture.runner.assembly_parts();
    let after = fixture.runner.context_builder.measure(
        &fixture.events,
        None,
        Some(backend.backend()),
        &parts.input(),
    );
    let hash_after = fixture.runner.context_builder.prompt_hash().expect("hash");
    assert_eq!(system, after.system, "compaction keeps the system prompt");
    assert_eq!(
        before.measurement.memory_files, after.measurement.memory_files,
        "the memory blocks stay frozen"
    );
    assert_eq!(hash_before, hash_after, "the prompt hash stays identical");
    assert!(
        !after.system.contains("late-memory"),
        "a memory written mid-session waits for the next session"
    );

    drop(remove_dir_all(&fixture.root));
    drop(remove_dir_all(&fixture.workspace));
}

/// The default policy keeps the trailing unanswered user input verbatim next
/// to the recent assistant turns.
#[tokio::test]
async fn test_verbatim_keeps_unanswered_input() {
    let session = SessionId::new();
    let mut events = vec![SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "first turn".into(),
        },
    }];
    for i in 0..6 {
        events.push(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("answer {i}"),
                thinking: None,
            },
        });
    }
    let pending = EventId::new();
    events.push(SessionLogEntry {
        id: pending,
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "pending prompt".into(),
        },
    });
    let policy = CompressPolicy::default();
    let manifest = build_manifest(&events, &policy, &FixedSummary, None)
        .await
        .manifest;
    let verbatim: Vec<EventId> = manifest
        .plan
        .iter()
        .filter(|g| g.disposition == Disposition::Verbatim)
        .flat_map(|g| g.event_ids.iter().copied())
        .collect();
    assert!(
        verbatim.contains(&pending),
        "the pending input stays verbatim"
    );
    let assistants: Vec<EventId> = events
        .iter()
        .filter_map(|e| match e.event {
            SessionEvent::AssistantMessage { .. } => Some(e.id),
            _ => None,
        })
        .collect();
    for id in &assistants[assistants.len() - 4..] {
        assert!(
            verbatim.contains(id),
            "a recent assistant turn stays verbatim"
        );
    }
    assert!(
        !verbatim.contains(&assistants[0]),
        "the earliest assistant turn is summarized"
    );
}

/// A tight token ceiling shrinks the verbatim tail but never folds the
/// trailing unanswered user input.
#[tokio::test]
async fn test_tight_budget_keeps_prompt() {
    let session = SessionId::new();
    let mut events = vec![SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "first turn".into(),
        },
    }];
    for i in 0..6 {
        events.push(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::AssistantMessage {
                text: format!("answer {i} {}", "word ".repeat(200)),
                thinking: None,
            },
        });
    }
    let pending = EventId::new();
    events.push(SessionLogEntry {
        id: pending,
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "pending prompt".into(),
        },
    });
    let policy = CompressPolicy {
        preserve_recent_tokens: 1,
        ..CompressPolicy::default()
    };
    let manifest = build_manifest(&events, &policy, &FixedSummary, None)
        .await
        .manifest;
    let group = manifest
        .plan
        .iter()
        .find(|g| g.event_ids.contains(&pending))
        .expect("pending input has a group");
    assert_eq!(
        group.disposition,
        Disposition::Verbatim,
        "the pending user input survives the token ceiling"
    );
}
