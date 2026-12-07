//! Real E2E for the memory closed loop: recall injects a durable
//! memory-recall attachment into the assembled message stream (merged into
//! user turn, not the system prompt, so the system prompt stays byte-frozen
//! for prompt-cache across turns), write persists facts from /save signals,
//! and compaction folds old memory-recall events out of the assembled context so
//! the injected-key de-dup set naturally empties and entries become eligible again.
//!
//! Uses a custom MemoryProvider that records calls and honors the injected_keys
//! param so the de-dup lifecycle is verifiable without a filesystem.

use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all};
use std::process::id;
use std::sync::{Arc, Mutex};

use houyicoder_api::memory::MemoryProvider;
use houyicoder_api::memory::MemoryWriteOutcome;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::provider::stream_from_response;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::{PFut, PStream};
use houyicoder_context::{
    MemoryEntry, MemoryError, MemoryRankHit, MemoryScope, MemoryType, SessionId,
};
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, InputItem, ModelCapabilities, OutputItem, ProviderError,
};
use houyicoder_protocol::llm::{LlmEvent, Usage};
use houyicoder_session::SessionStore;
use std::collections::HashSet;

use houyicoder_api::session::SessionLog;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{MemoryGates, MemoryRuntime, RunOutcome, Runner, ToolRegistry};
use houyicoder_memory::{InMemoryBackend, MarkdownMemoryProvider};

/// A memory provider that ranks every stored entry as a confident lexical
/// hit (skipping any key in injected_keys, the caller-built de-dup set) so the
/// loop injects without a semantic stage, and records every call so the
/// injected-state lifecycle is verifiable without a filesystem.
struct RecordingMemory {
    entries: Mutex<Vec<MemoryEntry>>,
    recall_count: Mutex<usize>,
    written: Mutex<Vec<MemoryEntry>>,
}

impl RecordingMemory {
    fn new() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            recall_count: Mutex::new(0),
            written: Mutex::new(Vec::new()),
        }
    }

    fn seed(&self, entry: MemoryEntry) {
        self.entries.lock().expect("entries").push(entry);
    }

    fn recall_count(&self) -> usize {
        *self.recall_count.lock().expect("recall count")
    }

    fn written_entries(&self) -> Vec<MemoryEntry> {
        self.written.lock().expect("written").clone()
    }
}

impl MemoryProvider for RecordingMemory {
    fn rank_candidates(&self, _query: &str, injected_keys: &HashSet<String>) -> Vec<MemoryRankHit> {
        *self.recall_count.lock().expect("recall count") += 1;
        self.entries
            .lock()
            .expect("entries")
            .iter()
            .filter(|e| !injected_keys.contains(&e.key))
            .map(|e| {
                // Score 2 is the confident-lexical floor, so recall settles
                // synchronously and never reaches a semantic stage.
                MemoryRankHit::new(
                    e.key.as_str(),
                    e.description.as_str(),
                    e.memory_type,
                    MemoryScope::Auto,
                    e.mtime_secs,
                    2,
                )
            })
            .collect()
    }

    fn show_memory(&self, key: &str) -> Option<MemoryEntry> {
        self.entries
            .lock()
            .expect("entries")
            .iter()
            .find(|e| e.key == key)
            .cloned()
    }

    fn write_in_scope(
        &self,
        entry: MemoryEntry,
        _scope: MemoryScope,
        _session_id: Option<&str>,
    ) -> Result<MemoryWriteOutcome, MemoryError> {
        self.written.lock().expect("written").push(entry);
        Ok(MemoryWriteOutcome::Created)
    }
}

/// One captured request: the instructions string plus the concatenated
/// user-message text the model received. The user text carries the
/// memory-recall attachment merged into the turn's user input.
#[derive(Clone)]
struct CapturedRequest {
    instructions: String,
    user_text: String,
}

impl CapturedRequest {
    fn from(req: &CompletionRequest) -> Self {
        let user_text = req
            .input
            .iter()
            .filter_map(|item| match item {
                InputItem::User { content } => Some(content.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        Self {
            instructions: req.instructions.clone(),
            user_text,
        }
    }
}

/// A provider that records each request before returning a canned final
/// response.
struct FinalResponseProvider {
    seen: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl FinalResponseProvider {
    fn record(&self, req: &CompletionRequest) {
        self.seen
            .lock()
            .expect("seen")
            .push(CapturedRequest::from(req));
    }
}

impl ModelProvider for FinalResponseProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.record(&req);
        let resp = CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".to_string(),
            finish_reason: None,
        };
        Box::pin(async move { Ok(resp) })
    }

    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.record(&req);
        stream_from_response(CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".to_string(),
            finish_reason: None,
        })
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// When static config.instructions are appended to the assembled system
/// prompt, the recalled memory still reaches the model via the message
/// stream — it is a tail attachment merged into the user turn, not part
/// of the system prompt.
/// This is the regression the durable-tail pivot prevents: memory used to live
/// in system_text, so a config.instructions replace silently dropped it.
#[tokio::test]
async fn test_instructions_override_keeps_memory() {
    let memory = Arc::new(RecordingMemory::new());
    memory.seed(MemoryEntry::new(
        "rust-conventions",
        "Prefer let chains in conditionals",
        MemoryType::Project,
    ));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinalResponseProvider { seen: seen.clone() });
    let store: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store.clone(),
        Some(memory.clone()),
        MemoryGates::new(true, true),
        None,
        None,
    );
    let runner = Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            instructions: "custom static instructions".to_string(),
            ..RunnerConfig::default()
        },
    )
    .install_memory(runtime);

    let session = SessionId::new();
    let result = runner
        .run(session, "help with rust conventions".into())
        .await;
    assert!(result.is_ok(), "run must succeed");
    let captured = seen.lock().expect("seen").clone();
    // The configured instructions are APPENDED to the assembled system prompt
    // (not a replace) so the byte-stable prefix survives for prompt-cache.
    // Both the assembled identity and the configured text are present.
    assert!(
        captured[0]
            .instructions
            .contains("You are houyicoder, an AI coding assistant"),
        "assembled system prompt kept (not replaced)"
    );
    assert!(
        captured[0]
            .instructions
            .contains("custom static instructions"),
        "configured instructions appended"
    );
    // Memory still reaches the model via the user-message text, not the
    // system prompt — the tail attachment is immune to it.
    assert!(
        captured[0].user_text.contains("Prefer let chains"),
        "memory must survive the instructions append via the user text: {}",
        captured[0].user_text
    );
}

fn runner_with_memory(provider: Arc<dyn ModelProvider>, memory: Arc<dyn MemoryProvider>) -> Runner {
    let store: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store.clone(),
        Some(memory),
        MemoryGates::new(true, true),
        None,
        None,
    );
    Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig::default(),
    )
    .install_memory(runtime)
}

/// The recalled memory entry appears in the user-message text the model
/// provider, NOT in the instructions (system prompt). This is the core
/// closed-loop assertion: memory is a durable tail attachment merged into the
/// turn's user input, so the system prompt stays byte-stable across turns
/// (prompt-cache friendly) — memory no longer lands in the system prompt.
#[tokio::test]
async fn test_recall_injects_user_text() {
    let memory = Arc::new(RecordingMemory::new());
    memory.seed(MemoryEntry::new(
        "rust-conventions",
        "Prefer let chains in conditionals",
        MemoryType::Project,
    ));

    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinalResponseProvider { seen: seen.clone() });
    let runner = runner_with_memory(provider, memory.clone());

    let session = SessionId::new();
    let result = runner
        .run(session, "help with rust conventions".into())
        .await;
    assert!(result.is_ok(), "run must succeed");
    assert!(matches!(result.unwrap().outcome, RunOutcome::FinalOutput(t) if t == "done"));

    let captured = seen.lock().expect("seen").clone();
    assert!(
        !captured.is_empty(),
        "the loop must have called the provider"
    );
    // Memory lands in the user-message text (merged attachment), not the
    // system prompt / instructions.
    assert!(
        captured[0].user_text.contains("Prefer let chains"),
        "recalled memory must appear in the user text: {}",
        captured[0].user_text
    );
    assert!(
        captured[0].user_text.contains("rust-conventions"),
        "memory key must appear in the user text"
    );
    assert!(
        !captured[0].instructions.contains("Prefer let chains"),
        "memory must NOT be in the system prompt (byte-frozen): {}",
        captured[0].instructions
    );
    assert!(memory.recall_count() > 0, "recall must have been called");
}

/// A /save signal in the user input is extracted and written via add after
/// the run completes. This is the deterministic fact-extraction path — no
/// model classifier on the hot path.
#[tokio::test]
async fn test_save_signal_writes_memory() {
    let memory = Arc::new(RecordingMemory::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinalResponseProvider { seen: seen.clone() });
    let runner = runner_with_memory(provider, memory.clone());

    let session = SessionId::new();
    let input = "/save test-fact user: Always verify before committing";
    let result = runner.run(session, input.into()).await;
    assert!(result.is_ok());

    let written = memory.written_entries();
    assert_eq!(written.len(), 1, "one fact must be written");
    assert_eq!(written[0].key, "test-fact");
    assert_eq!(written[0].memory_type, MemoryType::User);
    assert!(written[0].content.contains("Always verify"));
}

/// Compress does not call recall — recall fires only at the run-entry turn
/// boundary (per user query), never on the compaction path. The injected-key
/// reset is now an assembly-level effect (old memory-recall events fold
/// out), not a provider-side clear, so compress must not touch recall.
#[tokio::test]
async fn test_compress_does_not_recall() {
    let memory = Arc::new(RecordingMemory::new());
    memory.seed(MemoryEntry::new(
        "persisted-fact",
        "Use deterministic extraction not model classifiers",
        MemoryType::Feedback,
    ));

    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinalResponseProvider { seen: seen.clone() });
    let runner = runner_with_memory(provider, memory.clone());

    let session = SessionId::new();
    let _result = runner.run(session, "tell me about extraction".into()).await;
    let recall_after_run = memory.recall_count();
    assert!(recall_after_run > 0, "recall must fire during run");

    let progress = runner.compress(session).await;
    assert!(progress.is_ok(), "compress must not error");
    assert_eq!(
        memory.recall_count(),
        recall_after_run,
        "compress must not call recall"
    );
}

/// After compaction folds the oldest turn (its memory-recall attachment with
/// it) out of the assembled context, the injected-key scan empties and the next run
/// re-injects the entry. This is the full closed loop: recall → inject →
/// compress (folds memory-recall) → recall again. Needs enough assistant
/// turns that the default compress policy actually folds the oldest turn.
#[tokio::test]
async fn test_post_compress_recall_injects() {
    let memory = Arc::new(RecordingMemory::new());
    memory.seed(MemoryEntry::new(
        "cycled-fact",
        "Memory re-surfaces after compaction boundary",
        MemoryType::Project,
    ));

    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinalResponseProvider { seen: seen.clone() });
    let runner = runner_with_memory(provider, memory.clone());

    let session = SessionId::new();

    // Turn 1: recall fires, memory injected into the user text.
    let _result = runner.run(session, "tell me about memory".into()).await;
    let captured = seen.lock().expect("seen").clone();
    assert!(
        captured[0].user_text.contains("cycled-fact"),
        "memory must be injected in turn 1"
    );

    // Build enough assistant turns that compress (default tail_turns=4)
    // folds the oldest turn — and its memory-recall attachment — out of the
    // assembly. Turns 2..5 add nothing new (the cycled-fact key is
    // already in the view), so only turn 1 carries a memory-recall event.
    for _ in 1..5 {
        let _r = runner.run(session, "continue".into()).await;
    }

    // Compress: folds the oldest turn incl. its memory-recall event.
    let progress = runner.compress(session).await;
    assert!(progress.is_ok(), "compress must not error");
    assert!(
        progress.unwrap(),
        "compress must make progress (fold the oldest turn)"
    );

    // Turn after compress: injected-key scan is empty (memory-recall folded),
    // so recall re-injects the entry.
    let _result = runner
        .run(session, "tell me about memory again".into())
        .await;
    let captured = seen.lock().expect("seen").clone();
    let latest = captured.last().expect("at least one more turn ran");
    assert!(
        latest.user_text.contains("cycled-fact"),
        "memory must re-inject post-compress in the latest turn: {}",
        latest.user_text
    );
}

/// No memory wired: the recall path is opt-in — no memory-recall attachment
/// is injected into the user text, and no write happens. The memory
/// behavior guidance (the always-on what-to-save section in the system
/// prompt) is present by design; what is opt-in is the recall injection and
/// the write seam, both of which stay dormant with no provider. This
/// guards the recall/write opt-in seam, not the always-on guidance.
#[tokio::test]
async fn test_no_memory_no_change() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinalResponseProvider { seen: seen.clone() });
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        provider,
        ToolRegistry::new(),
        RunnerConfig::default(),
    );

    let session = SessionId::new();
    let result = runner.run(session, "normal prompt".into()).await;
    assert!(result.is_ok());
    let captured = seen.lock().expect("seen").clone();
    assert!(!captured.is_empty());
    assert!(
        !captured[0].user_text.contains("# Recalled memories"),
        "no recalled-memories attachment injected when no provider is wired"
    );
    assert!(
        !captured[0].instructions.contains("# Recalled memories"),
        "no recalled-memories in the system prompt either"
    );
}

/// No word-count gate sits between the turn and the provider, single words
/// included — a whitespace word count would reject a no-space CJK query, so
/// a no-signal query is the provider tokenizer's to drop. The stub reports
/// every seeded entry, so the attachment assertion shows a provider answer
/// reaching the turn's user text.
#[tokio::test]
async fn test_single_word_reaches_provider() {
    let memory = Arc::new(RecordingMemory::new());
    memory.seed(MemoryEntry::new(
        "rust-conventions",
        "Prefer let chains in conditionals",
        MemoryType::Project,
    ));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(FinalResponseProvider { seen: seen.clone() });
    let runner = runner_with_memory(provider, memory.clone());

    let session = SessionId::new();
    let _result = runner.run(session, "hi".into()).await;
    assert_eq!(
        memory.recall_count(),
        1,
        "a single-word query must reach the provider"
    );
    let captured = seen.lock().expect("seen").clone();
    assert!(
        captured[0].user_text.contains("Prefer let chains"),
        "a provider answer reaches the model as the recall attachment: {}",
        captured[0].user_text
    );
    // A multi-word query on a fresh session recalls once too.
    let session2 = SessionId::new();
    let _result = runner.run(session2, "help with rust".into()).await;
    assert_eq!(memory.recall_count(), 2, "each turn recalls once");
}

struct FailureStepModel {
    step: Mutex<usize>,
    seen_requests: Mutex<Vec<CapturedRequest>>,
}

impl FailureStepModel {
    fn next_response(&self) -> CompletionResponse {
        let mut s = self.step.lock().expect("step");
        *s += 1;
        if *s == 1 {
            CompletionResponse {
                output: vec![OutputItem::ToolCall {
                    id: "call_bad_write".into(),
                    name: "write".into(),
                    input: serde_json::json!({ "path": "/dir/io.rs" }), // missing content
                }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            }
        } else {
            CompletionResponse {
                output: vec![OutputItem::Text {
                    text: "done".into(),
                }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            }
        }
    }
}

impl ModelProvider for FailureStepModel {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.seen_requests
            .lock()
            .expect("seen")
            .push(CapturedRequest::from(&req));
        let resp = self.next_response();
        Box::pin(async move { Ok(resp) })
    }
    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.seen_requests
            .lock()
            .expect("seen")
            .push(CapturedRequest::from(&req));
        stream_from_response(self.next_response())
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

struct FakeWriteTool;
impl Tool for FakeWriteTool {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> &str {
        "fake write tool requiring path and content"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        })
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        _input: serde_json::Value,
    ) -> PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async { Ok(serde_json::json!({ "ok": true })) })
    }
}

/// When an unrunnable tool call or an executed tool failure occurs mid-turn,
/// local failure recall fires and injects relevant lessons into the next request.
#[tokio::test]
async fn test_failure_recall_next_request() {
    let root = temp_dir().join(format!("memory_failure_loop_{}_{}", id(), SessionId::new()));
    create_dir_all(&root).expect("temp memory root");
    let memory = Arc::new(MarkdownMemoryProvider::new(root.clone()));
    memory
        .write_in_scope(
            MemoryEntry::new(
                "lesson-tool-call-shape-refusals",
                "Shape refusal on io.rs: write: content required. Change arguments instead of repeating.",
                MemoryType::Feedback,
            )
            .with_meta("Change shape when a call fails validation.", 0),
        MemoryScope::Auto, None)
        .expect("seed failure lesson");

    let model = Arc::new(FailureStepModel {
        step: Mutex::new(0),
        seen_requests: Mutex::new(Vec::new()),
    });
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(FakeWriteTool));

    let store: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runtime = MemoryRuntime::from_parts(
        store.clone(),
        Some(memory),
        MemoryGates::new(true, true),
        None,
        None,
    );
    let runner =
        Runner::new(store, model.clone(), tools, RunnerConfig::default()).install_memory(runtime);

    let session = SessionId::new();
    let result = runner
        .run(session, "please update the greeting banner".into())
        .await;
    let _cleanup = remove_dir_all(&root);
    assert!(result.is_ok());

    let captured = model.seen_requests.lock().expect("seen").clone();
    assert_eq!(captured.len(), 2, "runner took exactly two steps");
    assert!(
        !captured[0]
            .user_text
            .contains("lesson-tool-call-shape-refusals"),
        "step 0 must not carry the lesson on an unrelated opening prompt: {}",
        captured[0].user_text
    );
    assert!(
        captured[1]
            .user_text
            .contains("lesson-tool-call-shape-refusals"),
        "step 1 request must contain the recalled failure lesson: {}",
        captured[1].user_text
    );
}
