//! Gate tests for the memory-recall path: the cumulative byte cap and the
//! auto_memory toggle. Call memory.recall directly (no run) so the
//! assembled context is never tokenized — the gates read byte counts and a bool,
//! not tokens, and the tests stay sub-millisecond under any tokenizer.

use super::*;
use crate::agent::MemoryRuntime;
use crate::provider::test_support::FakeProvider;
use houyicoder_api::memory::MemoryProvider;
use houyicoder_api::provider::stream_from_response;
use houyicoder_context::EventId;
use houyicoder_context::{
    MemoryEntry, MemoryScope, MemoryType, SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_memory::InMemoryBackend;
use houyicoder_memory::KeywordRecallProvider;
use houyicoder_memory::MarkdownMemoryProvider;
use houyicoder_protocol::frontend::context::ContextFileEntry;
use houyicoder_protocol::llm::CompletionRequest;
use houyicoder_protocol::llm::{CompletionResponse, ModelCapabilities, OutputItem, ProviderError};
use houyicoder_protocol::llm::{LlmEvent, Usage};
use houyicoder_resilience::Retry;
use houyicoder_session::SessionStore;
use std::env::temp_dir;
use std::fs;
use std::fs::remove_dir_all;
use std::process::id;
use std::sync::Arc;

fn runner_with(provider: Arc<dyn ModelProvider>, tools: ToolRegistry) -> Runner {
    Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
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

/// A provider stub used by the gate tests (the run path is not exercised;
/// memory.recall is called directly, so this only needs to satisfy the
/// constructor).
struct StubGateProvider;

impl ModelProvider for StubGateProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async {
            Ok(CompletionResponse {
                output: vec![OutputItem::Text {
                    text: "done".into(),
                }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            })
        })
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        stream_from_response(CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        })
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// The cumulative byte cap skips recall once the session has injected enough
/// memory. A pre-populated memory-recall event over the 60KB cap means the
/// next inject does not call recall, so no new memory-recall event is
/// appended. Calls memory.recall directly (no run) — the gate reads
/// byte counts, not tokens.
#[tokio::test]
async fn test_byte_cap_skips_recall() {
    let provider: Arc<dyn ModelProvider> = Arc::new(StubGateProvider);
    let memory: Arc<dyn MemoryProvider> =
        Arc::new(KeywordRecallProvider::with_entries(vec![MemoryEntry::new(
            "fact-key",
            "matching fact content here",
            MemoryType::Project,
        )]));
    let mut runner = runner_with(provider, ToolRegistry::new());
    runner.memory.install_provider(memory);
    let session = SessionId::new();
    // A user input that matches the seeded entry, plus a memory-recall
    // event over the 60KB cap. The byte-cap gate fires before the query
    // reaches the provider, so recall is skipped.
    for kind in [
        SessionEvent::UserInput {
            text: "matching fact query".into(),
        },
        SessionEvent::MemoryRecall {
            text: "x".repeat(60 * 1024 + 100),
            keys: vec!["saturated".into()],
            bytes: (60 * 1024 + 100) as u32,
            duration_ms: None,
            origin: None,
        },
    ] {
        runner
            .store()
            .append(SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: kind,
            })
            .await
            .unwrap();
    }
    runner.memory.recall(session, None).await.unwrap();
    let events = runner.store().replay(session).await.unwrap();
    let recall_events = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::MemoryRecall { .. }))
        .count();
    assert_eq!(
        recall_events, 1,
        "byte cap must skip recall when the session is saturated"
    );
}

/// A successful recall (auto_memory on, multi-word matching query, under the
/// byte cap) appends a MemoryRecall event whose durable bytes field equals
/// the rendered recall text length — the self-evolution loop reads this
/// cost dimension from the log without re-measuring. Covers the emit path.
#[tokio::test]
async fn test_recall_records_bytes() {
    let provider: Arc<dyn ModelProvider> = Arc::new(StubGateProvider);
    let memory: Arc<dyn MemoryProvider> =
        Arc::new(KeywordRecallProvider::with_entries(vec![MemoryEntry::new(
            "fact-key",
            "matching fact content here",
            MemoryType::Project,
        )]));
    let mut runner = runner_with(provider, ToolRegistry::new());
    runner.memory.install_provider(memory);
    let session = SessionId::new();
    runner
        .store()
        .append(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "matching fact query".into(),
            },
        })
        .await
        .unwrap();
    runner.memory.recall(session, None).await.unwrap();
    let events = runner.store().replay(session).await.unwrap();
    let recalled = events
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::MemoryRecall { text, bytes, .. } => Some((text.clone(), *bytes)),
            _ => None,
        })
        .expect("a matching query appends a memory-recall event");
    assert_eq!(
        recalled.1 as usize,
        recalled.0.len(),
        "bytes field == rendered recall text length"
    );
    assert!(recalled.1 > 0, "the recall payload is non-empty");
}

/// auto_memory off skips turn-entry recall even when the store has a matching
/// entry + the query is multi-word: the toggle gate is the first check, before
/// the byte-cap/query gates. Covers the toggle gate line.
#[tokio::test]
async fn test_toggle_off_skips_recall() {
    let provider: Arc<dyn ModelProvider> = Arc::new(StubGateProvider);
    let memory: Arc<dyn MemoryProvider> =
        Arc::new(KeywordRecallProvider::with_entries(vec![MemoryEntry::new(
            "fact-key",
            "matching fact content here",
            MemoryType::Project,
        )]));
    let mut runner = runner_with(provider, ToolRegistry::new());
    runner.memory.set_auto_memory(false);
    runner.memory.install_provider(memory);
    let session = SessionId::new();
    runner
        .store()
        .append(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::UserInput {
                text: "matching fact query".into(),
            },
        })
        .await
        .unwrap();
    runner.memory.recall(session, None).await.unwrap();
    let events = runner.store().replay(session).await.unwrap();
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.event, SessionEvent::MemoryRecall { .. })),
        "auto_memory off must skip recall entirely"
    );
}

/// The frozen index obeys the same auto-memory gate as recall: a disabled
/// gate injects no index even with entries on disk, and re-enabling rebuilds
/// from the store instead of replaying a disabled-era snapshot.
#[test]
fn test_memory_index_respects_gate() {
    let root = temp_dir().join(format!("mem-gate-{}-{}", id(), line!()));
    drop(fs::remove_dir_all(&root));
    fs::create_dir_all(&root).expect("mkdir");
    let memory: Arc<dyn MemoryProvider> = Arc::new(MarkdownMemoryProvider::new(root.clone()));
    memory
        .write_in_scope(
            MemoryEntry::new("gated-key", "carries a description", MemoryType::Project),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let mut runtime = MemoryRuntime::new(store.clone());
    runtime.install_provider(memory.clone());
    let runner = Runner::new(
        store,
        Arc::new(FakeProvider::new(vec![])),
        ToolRegistry::new(),
        RunnerConfig::default(),
    )
    .install_memory(runtime);
    runner.set_auto_memory(false);
    assert_eq!(
        runner.format_memory_index(),
        None,
        "a disabled gate injects no index even with entries on disk"
    );
    runner.set_auto_memory(true);
    let reopened = runner.format_memory_index().expect("gate on rebuilds");
    assert!(
        reopened.contains("gated-key"),
        "re-enabling rebuilds rather than replaying a disabled-era cache: {reopened}"
    );
    drop(remove_dir_all(&root));
}

/// The memory rows a session measurement reports, for the index-freeze cases.
async fn memory_rows(runner: &Runner, session: SessionId) -> Vec<ContextFileEntry> {
    runner
        .session_measurement(session)
        .await
        .expect("measure the session")
        .memory_files
}

/// The /context rows report the stored memories the frozen prompt index
/// carries, and stop reporting them once the gate is off: a row is a cost the
/// request pays, so it follows the index rather than the live store.
///
/// The index is held across turns for a cache-stable prefix, so a memory
/// written after the freeze reaches the prompt only at the next refresh point.
/// The row must not appear before then, or the view would report a cost this
/// request does not carry.
#[tokio::test]
async fn test_memory_index_holds() {
    let root = temp_dir().join(format!("mem-drill-{}-{}", id(), line!()));
    drop(remove_dir_all(&root));
    fs::create_dir_all(&root).expect("mkdir store");
    let memory: Arc<dyn MemoryProvider> = Arc::new(MarkdownMemoryProvider::new(root.clone()));
    memory
        .write_in_scope(
            MemoryEntry::new(
                "drill-key",
                "a description the prompt carries",
                MemoryType::Project,
            ),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let mut runtime = MemoryRuntime::new(store.clone());
    runtime.install_provider(memory.clone());
    // A cwd holding no project memory file, so the memory index is the only
    // memory row the measurement can produce.
    let cwd = temp_dir().join(format!("mem-drill-cwd-{}-{}", id(), line!()));
    drop(remove_dir_all(&cwd));
    fs::create_dir_all(&cwd).expect("mkdir cwd");
    let runner = Runner::new(
        store,
        Arc::new(FakeProvider::new(vec![])),
        ToolRegistry::new(),
        RunnerConfig::default(),
    )
    .with_cwd(cwd.clone())
    .install_memory(runtime);

    let session = SessionId::new();
    // One aggregate row covers the whole index, whatever it holds: the
    // drill-down stays file-level instead of expanding one row per memory.
    let rows = memory_rows(&runner, session).await;
    assert_eq!(rows.len(), 1, "one row for the index, got {rows:?}");
    assert_eq!(rows[0].label, "Memory index (1 entry)");
    assert!(
        rows[0].tokens > 0,
        "the row reports what the index costs the prompt"
    );

    // Written after the freeze: the prompt does not carry its line yet.
    memory
        .write_in_scope(
            MemoryEntry::new(
                "written-later",
                "not in the frozen index yet",
                MemoryType::Project,
            ),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    let rows = memory_rows(&runner, session).await;
    assert_eq!(
        rows[0].label, "Memory index (1 entry)",
        "a memory written after the freeze costs this request nothing"
    );

    // Past the refresh point the index carries it.
    runner.memory.invalidate_index_snapshot();
    let rows = memory_rows(&runner, session).await;
    assert_eq!(
        rows[0].label, "Memory index (2 entries)",
        "the refresh point brings the new memory into the index"
    );

    // Gate off injects no index at all, so no stored memory costs anything.
    runner.set_auto_memory(false);
    let rows = memory_rows(&runner, session).await;
    assert!(rows.is_empty(), "gate off injects no index: {rows:?}");
    drop(remove_dir_all(&root));
    drop(remove_dir_all(&cwd));
}
