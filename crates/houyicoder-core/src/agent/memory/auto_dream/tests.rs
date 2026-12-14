use super::fork::build_forked_dream_runner;
use super::*;
use std::sync::{Arc, Mutex as StdMutex};

use houyicoder_api::agent_event::{
    AgentEventHandlers, MemoryChange, MemoryChangeOrigin, MemoryChangedEvent, MemoryOperation,
};
use houyicoder_context::{MemoryEntry, MemoryError, MemoryOrigin, MemoryScope, MemoryType};
use houyicoder_memory::InMemoryBackend;
use houyicoder_memory::MarkdownMemoryProvider;
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, LlmEvent, ModelCapabilities, OutputItem, ProviderError,
    Usage,
};
use houyicoder_session::SessionStore;

use crate::agent::reward_snapshot::FailureCollision;
use crate::agent::reward_snapshot::FailureHotspot;
use crate::agent::reward_snapshot::RedundantCluster;
use crate::agent::reward_snapshot::RewardSnapshot;
use crate::agent::runner_config::RunnerConfig;
use crate::agent::tools::MemoryWriteTool;
use crate::observability::evolution::RedundancyKind;
use crate::provider::test_support::FakeProvider;
use houyicoder_api::memory::{MemoryProvider, MemoryWriteOutcome};
use houyicoder_api::provider::stream_from_response;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::{PFut, PStream};
use houyicoder_context::MemorySummary;
use std::env;
use std::fs::FileTimes;
use std::fs::OpenOptions;
use std::fs::create_dir_all;
use std::fs::read_dir;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::process::id;
use std::thread::sleep;
use std::time::Duration;
use std::time::Instant;
use std::time::UNIX_EPOCH;

struct RecordingChanges(StdMutex<Vec<MemoryChangedEvent>>);
impl RecordingChanges {
    fn new() -> (AgentEventHandlers, Arc<Self>) {
        let inner = Arc::new(Self(StdMutex::new(Vec::new())));
        let captured = Arc::clone(&inner);
        let mut events = AgentEventHandlers::default();
        events.set_memory_changed(Arc::new(move |event| {
            captured.0.lock().expect("changes").push(event);
        }));
        (events, inner)
    }

    fn summaries(&self) -> Vec<(usize, MemoryChangeOrigin)> {
        self.0
            .lock()
            .expect("changes")
            .iter()
            .map(|event| (event.changes.len(), event.origin))
            .collect()
    }

    fn events(&self) -> Vec<MemoryChangedEvent> {
        self.0.lock().expect("changes").clone()
    }
}

// -- ConsolidationLock tests --

/// Environment naming the memory root a child holds the dream lock on.
const CHILD_ROOT_ENV: &str = "HOUYICODER_DREAM_TEST_ROOT";
/// Markers the child and its parent poll, so neither waits on a shared clock.
const READY_MARKER: &str = "child.ready";
const RELEASE_MARKER: &str = "child.release";
/// Deadline for the child to take the lock or finish its side.
const CHILD_DEADLINE: Duration = Duration::from_secs(30);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("auto-dream-{tag}-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_lock_absent_returns_zero() {
    let dir = temp_dir("absent");
    let lock = ConsolidationLock::new(&dir);
    assert_eq!(lock.last_consolidated_at(), 0, "absent lock returns 0");
    drop(remove_dir_all(&dir));
}

#[test]
fn test_lock_acquire_then_record() {
    let dir = temp_dir("acquire");
    let lock = ConsolidationLock::new(&dir);
    let mut claim = lock.try_acquire().expect("an absent lock is claimable");
    assert!(lock.try_acquire().is_none(), "a live claim blocks a second");
    claim.record_consolidation();
    assert!(lock.last_consolidated_at() > 0, "record stamps the mtime");
    drop(claim);
    assert!(lock.try_acquire().is_some(), "the claim frees on drop");
    drop(remove_dir_all(&dir));
}

/// A claim on a fresh store must not read as a consolidation: creating the
/// lock file sets its mtime, and an uncompleted claim has to put the
/// last-success fingerprint back. Otherwise the first reward dream on a new
/// project closes the full dream's interval gate for a whole day.
#[test]
fn test_fresh_claim_keeps_zero() {
    let dir = temp_dir("fresh-claim");
    let lock = ConsolidationLock::new(&dir);
    let claim = lock.try_acquire().expect("a fresh store is claimable");
    drop(claim);
    assert_eq!(
        lock.last_consolidated_at(),
        0,
        "an uncompleted claim must not read as a consolidation"
    );
    drop(remove_dir_all(&dir));
}

/// Recording through the held claim advances the fingerprint while the claim is
/// alive, and a confirmed claim keeps that fingerprint when it drops.
#[test]
fn test_record_stamps_held_claim() {
    let dir = temp_dir("record-held");
    let lock = ConsolidationLock::new(&dir);
    let prior = now_secs().saturating_sub(3600);
    drop(write(lock_path(&dir), "old"));
    set_mtime(&lock_path(&dir), prior);
    let mut claim = lock.try_acquire().expect("an old lock is claimable");
    claim.record_consolidation();
    let fingerprinted = lock.last_consolidated_at();
    assert!(
        fingerprinted > prior,
        "recording while the claim is held advances the fingerprint: {fingerprinted} vs {prior}"
    );
    drop(claim);
    assert_eq!(
        lock.last_consolidated_at(),
        fingerprinted,
        "a confirmed claim keeps its fingerprint on drop"
    );
    drop(remove_dir_all(&dir));
}

/// A reward dream claims the same slot as a full dream without moving the
/// last-success fingerprint: only a completed full dream advances the interval
/// gate, so the reward pass cannot postpone the full one.
#[test]
fn test_claim_keeps_stamp() {
    let dir = temp_dir("claim-keeps-fingerprint");
    let lock = ConsolidationLock::new(&dir);
    let prior_at = now_secs().saturating_sub(3600);
    drop(write(lock_path(&dir), "old"));
    set_mtime(&lock_path(&dir), prior_at);
    let _claim = lock.try_acquire().expect("an old lock is claimable");
    assert_eq!(
        lock.last_consolidated_at(),
        prior_at,
        "claiming the slot must not move the last-success fingerprint"
    );
    drop(remove_dir_all(&dir));
}

#[test]
fn test_claim_blocks_second() {
    let dir = temp_dir("two-owners");
    let lock = ConsolidationLock::new(&dir);
    let claim = lock.try_acquire().expect("the first claim wins");
    let other = ConsolidationLock::new(&dir);
    assert!(
        other.try_acquire().is_none(),
        "one live dream holds the store"
    );
    drop(claim);
    assert!(
        other.try_acquire().is_some(),
        "the slot frees once the claim drops"
    );
    drop(remove_dir_all(&dir));
}

/// The dream claim is refused while a different process holds the lock. Two
/// handles in one process exercise the same primitive, but the guarantee is
/// about separate processes, so one side of this test runs as a child of the
/// test binary.
#[test]
fn test_claim_refused_across_processes() {
    let Ok(root) = env::var(CHILD_ROOT_ENV) else {
        return run_holder_parent();
    };
    let dir = PathBuf::from(root);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path(&dir))
        .expect("open the dream lock");
    file.lock().expect("hold the dream lock");
    write(dir.join(READY_MARKER), b"").expect("signal ready");
    assert!(
        wait_for(&dir.join(RELEASE_MARKER)),
        "the parent must release the child"
    );
}

/// The parent half of the cross-process claim test: start a child that holds
/// the lock, check the claim is refused, then check it frees once the child
/// exits.
#[expect(clippy::disallowed_methods, reason = "the test starts its own binary")]
fn run_holder_parent() {
    let dir = temp_dir("child-holder");
    let mut child = Command::new(env::current_exe().expect("the test binary path"))
        .arg("--exact")
        .arg("agent::memory::auto_dream::tests::test_claim_refused_across_processes")
        .arg("--nocapture")
        .env(CHILD_ROOT_ENV, &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the child process");
    assert!(
        wait_for(&dir.join(READY_MARKER)),
        "the child must take the lock before the parent claims"
    );
    let lock = ConsolidationLock::new(&dir);
    assert!(
        lock.try_acquire().is_none(),
        "a claim must be refused while another process holds the lock"
    );
    write(dir.join(RELEASE_MARKER), b"").expect("release the child");
    wait_child(&mut child);
    assert!(
        lock.try_acquire().is_some(),
        "the slot frees once the child exits"
    );
    remove_dir_all(&dir).ok();
}

fn wait_for(path: &Path) -> bool {
    let deadline = Instant::now() + CHILD_DEADLINE;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        sleep(Duration::from_millis(2));
    }
    false
}

fn wait_child(child: &mut Child) {
    let status = child.wait().expect("the child exits");
    assert!(status.success(), "the child failed");
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join(LOCK_FILE)
}

fn set_mtime(path: &Path, secs: u64) {
    let times = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(secs));
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        drop(file.set_times(times));
    }
}

// -- prompt tests --

#[test]
fn test_prompt_has_phases_root() {
    let listing = vec![MemorySummary::new(
        "user-prefers-terse",
        "User prefers terse responses",
        MemoryType::Feedback,
        MemoryScope::Auto,
        100,
    )];
    let prompt = build_consolidation_prompt(
        "/tmp/test-memory",
        &listing,
        "# Memory index\n\n- foo\n",
        &[],
        0,
        None,
    );
    assert!(prompt.contains("Phase 1 — Orient"));
    assert!(prompt.contains("Phase 2 — Consolidate"));
    assert!(prompt.contains("Phase 3 — Prune"));
    assert!(prompt.contains("/tmp/test-memory"));
    assert!(prompt.contains("user-prefers-terse"), "listing is injected");
    assert!(prompt.contains("# Memory index"), "index text is injected");
    assert!(
        prompt.contains("Recall frequency"),
        "stats section is present"
    );
    assert!(
        prompt.contains("dead weight"),
        "Prune phase references the recall-frequency signal"
    );
    // Phase 4 (Scope flow) instructs promote/demote so the dream moves
    // high-recall or high-violation rules into the project scope.
    assert!(
        prompt.contains("Phase 4"),
        "Scope-flow phase is present in the prompt"
    );
    assert!(
        prompt.contains("replaces"),
        "prompt instructs consolidation via replaces"
    );
}

/// The listing names each entry's storage scope, which is what lets the dream
/// answer a read that is refused for a key stored in two scopes.
#[test]
fn test_listing_names_scope() {
    let listing = vec![
        MemorySummary::new(
            "rule-x",
            "a rule in the project root",
            MemoryType::Project,
            MemoryScope::Project,
            100,
        ),
        MemorySummary::new(
            "rule-y",
            "a rule in the auto root",
            MemoryType::Feedback,
            MemoryScope::Auto,
            200,
        ),
    ];
    let rendered = format_listing(&listing);
    assert!(
        rendered.contains("scope=project"),
        "the project copy is labelled: {rendered}"
    );
    assert!(
        rendered.contains("scope=auto"),
        "the auto copy is labelled: {rendered}"
    );
}

#[test]
fn test_prompt_empty_listing_notes() {
    let prompt = build_consolidation_prompt("/tmp/m", &[], "", &[], 0, None);
    assert!(prompt.contains("(no memories yet"), "empty listing noted");
}

/// The recall-frequency block renders hits + age so the dream can spot
/// dead weight, and notes a fresh store when stats are empty.
#[test]
fn test_prompt_stats_hits_age() {
    let stats = vec![MemoryRecallStats {
        key: "stale-rule".into(),
        recall_hits: 0,
        gate_violations: 0,
        occurrences: 1,
        last_access_ts: 0,
    }];
    let prompt = build_consolidation_prompt("/tmp/m", &[], "", &stats, 0, None);
    assert!(prompt.contains("stale-rule"));
    assert!(prompt.contains("0 hits"));
    assert!(
        prompt.contains("never recalled"),
        "zero last_access = never"
    );
    // Non-empty stats must not print the fresh-store note.
    assert!(
        !prompt.contains("fresh store"),
        "non-empty stats do not print the fresh-store note"
    );
}

#[test]
fn test_prompt_empty_notes_fresh() {
    let prompt = build_consolidation_prompt("/tmp/m", &[], "", &[], 0, None);
    assert!(
        prompt.contains("no recall stats yet"),
        "empty stats note the fresh-store state"
    );
}

// -- DreamRunner gate tests --

/// A memory provider with a real filesystem root so memory_root returns
/// a non-empty path; records adds/deletes so the gate test can assert
/// the forked dream wrote through.
struct FsMemory {
    root: PathBuf,
    written: StdMutex<Vec<MemoryEntry>>,
}
impl FsMemory {
    fn new(root: PathBuf) -> Self {
        create_dir_all(&root).unwrap();
        Self {
            root,
            written: StdMutex::new(Vec::new()),
        }
    }
}
impl MemoryProvider for FsMemory {
    fn write_in_scope(
        &self,
        e: MemoryEntry,
        _scope: MemoryScope,
        _session_id: Option<&str>,
    ) -> Result<MemoryWriteOutcome, MemoryError> {
        self.written.lock().expect("w").push(e);
        Ok(MemoryWriteOutcome::Created)
    }
    fn memory_root(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }
    /// Count .md topic files in the root newer than the given timestamp
    /// (seconds since epoch). The dream gate calls this to decide whether
    /// new material landed; the stub matches the markdown provider so the
    /// gate tests can drive the memory-delta path without the real provider.
    fn count_new_since(&self, since: u64) -> usize {
        read_dir(&self.root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
                    .filter(|e| {
                        e.metadata()
                            .ok()
                            .and_then(|m| m.modified().ok())
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .is_some_and(|d| d.as_secs() > since)
                    })
                    .count()
            })
            .unwrap_or(0)
    }
}

/// A scripted provider: the forked dream's single call emits a
/// save_memory call (the dream consolidating one fact); the next call
/// emits a final text so the loop ends within max_turns.
struct DreamProvider {
    calls: StdMutex<usize>,
}
impl ModelProvider for DreamProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        let mut c = self.calls.lock().expect("c");
        *c += 1;
        let n = *c;
        drop(c);
        Box::pin(async move { Ok(scripted(n)) })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let mut c = self.calls.lock().expect("c");
        *c += 1;
        let n = *c;
        drop(c);
        stream_from_response(scripted(n))
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}
fn scripted(n: usize) -> CompletionResponse {
    if n == 1 {
        CompletionResponse {
            output: vec![
                OutputItem::Text {
                    text: "Consolidating one fact.".into(),
                },
                OutputItem::ToolCall {
                    id: "s1".into(),
                    name: "memory_write".into(),
                    input: serde_json::json!({
                        "key": "dream-fact",
                        "description": "A fact the dream consolidated",
                        "type": "project",
                        "content": "A consolidated fact with an absolute date."
                    }),
                },
            ],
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

fn dream_runner(
    memory: Arc<FsMemory>,
    provider: Arc<dyn ModelProvider>,
) -> (Arc<DreamRunner>, PathBuf) {
    let root = memory.memory_root();
    let ephemeral: Arc<dyn SessionLog> =
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let cwd = std::env::temp_dir().join(format!("dream-cwd-{}", id()));
    create_dir_all(&cwd).unwrap();
    let config = RunnerConfig {
        max_turns: DEFAULT_DREAM_MAX_TURNS,
        ..RunnerConfig::default()
    };
    let dream = Arc::new(DreamRunner::new(
        ephemeral,
        provider,
        memory as Arc<dyn MemoryProvider>,
        cwd,
        config,
    ));
    (dream, PathBuf::from(root))
}

/// When the lock is recent (within the stale window), the gate closes:
/// no fork is spawned, no write lands.
#[tokio::test]
async fn test_gate_closed_lock_recent() {
    let root = temp_dir("closed");
    let memory = Arc::new(FsMemory::new(root.clone()));
    // Stamp a recent lock so the time-gate closes.
    write(root.join(LOCK_FILE), "pid").unwrap();
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    dream.execute_dream(None);
    dream.drain_pending(Duration::from_secs(1)).await;
    assert_eq!(
        memory.written.lock().expect("w").len(),
        0,
        "gate closed → no forked write"
    );
    drop(remove_dir_all(&root));
}

/// A reward snapshot with blind retries (retry_after_error >= threshold)
/// fires the reward-dream path: the lighter, sooner pass that skips the
/// dream-lock and caps max_turns. The forked agent runs; the dream-lock
/// mtime is left untouched so the 24h full dream still fires on its own
/// cadence. The gate keys on retry_after_error (agent decision), not
/// fail_count (world state).
#[tokio::test]
async fn test_reward_dream_blind_retry() {
    let root = temp_dir("reward-dream");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let reward = RewardSnapshot {
        retry_after_error: 2,
        failures: vec![FailureHotspot {
            tool: "bash".into(),
            fail_count: 2,
            top_reasons: vec!["exit 1".into()],
        }],
        ..Default::default()
    };
    dream.execute_dream(Some(reward));
    dream.drain_pending(Duration::from_secs(5)).await;
    let calls = *provider.calls.lock().expect("calls");
    assert!(calls > 0, "reward-dream spawned the forked agent");
    drop(remove_dir_all(&root));
}

/// A retry count with no failure hotspot carries no lesson to extract: the
/// count can come from earlier sessions while the current one saw no
/// failure. The reward dream must not spend a fork on that empty pass.
#[tokio::test]
async fn test_reward_needs_failure() {
    let root = temp_dir("reward-headless");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let reward = RewardSnapshot {
        retry_after_error: 5,
        ..Default::default()
    };
    dream.execute_dream(Some(reward));
    dream.drain_pending(Duration::from_secs(5)).await;
    assert_eq!(
        *provider.calls.lock().expect("calls"),
        0,
        "no failure hotspot means nothing to reflect on"
    );
    drop(remove_dir_all(&root));
}

/// The retry count is cumulative for the session, so the same snapshot
/// arrives on every later turn. A reward dream that already consumed the
/// count must not be re-armed by it.
#[tokio::test]
async fn test_reward_watermark() {
    let root = temp_dir("reward-watermark");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let snapshot = || RewardSnapshot {
        retry_after_error: 2,
        failures: vec![FailureHotspot {
            tool: "bash".into(),
            fail_count: 2,
            top_reasons: vec!["exit 1".into()],
        }],
        ..Default::default()
    };
    dream.execute_dream(Some(snapshot()));
    dream.drain_pending(Duration::from_secs(5)).await;
    let first = *provider.calls.lock().expect("calls");
    assert!(first > 0, "the first pass reflects on the retries");
    dream.execute_dream(Some(snapshot()));
    dream.drain_pending(Duration::from_secs(5)).await;
    assert_eq!(
        *provider.calls.lock().expect("calls"),
        first,
        "the consumed count does not re-arm the gate"
    );
    drop(remove_dir_all(&root));
}

/// A same-class failure collision (no byte-equal retry) is its own reward
/// signal: the gate arms on collision_peak, so a burst of the same avoidable
/// mistake fires a reward dream even when retry_after_error stays at zero.
#[tokio::test]
async fn test_reward_collision_arms() {
    let root = temp_dir("reward-collision");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let reward = RewardSnapshot {
        failures: vec![FailureHotspot {
            tool: "write".into(),
            fail_count: 2,
            top_reasons: vec!["comment block too dense".into()],
        }],
        failure_collisions: vec![FailureCollision {
            tool: "write".into(),
            target: "comment block too dense".into(),
            class: "comment block too dense".into(),
            count: 2,
        }],
        collision_peak: 2,
        ..Default::default()
    };
    dream.execute_dream(Some(reward));
    dream.drain_pending(Duration::from_secs(5)).await;
    assert!(
        *provider.calls.lock().expect("calls") > 0,
        "a same-class collision burst spawns the reward dream"
    );
    drop(remove_dir_all(&root));
}

/// A block-only session has no executed failures, so the failures list stays
/// empty, yet consecutive same-rule blocks are exactly the avoidable repeat the
/// dream exists to reflect on. The gate must open on the collision alone, not
/// require a non-empty failures list first.
#[tokio::test]
async fn test_collision_alone_opens_gate() {
    let root = temp_dir("reward-collision-only");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let reward = RewardSnapshot {
        failures: Vec::new(),
        failure_collisions: vec![FailureCollision {
            tool: "write".into(),
            target: "write".into(),
            class: "exceeds the cap".into(),
            count: 2,
        }],
        collision_peak: 2,
        ..Default::default()
    };
    dream.execute_dream(Some(reward));
    dream.drain_pending(Duration::from_secs(5)).await;
    assert!(
        *provider.calls.lock().expect("calls") > 0,
        "a collision with no executed failure still wakes the dream"
    );
    drop(remove_dir_all(&root));
}

/// Once the collision peak is consumed, the same peak does not re-arm the gate.
#[tokio::test]
async fn test_reward_collision_watermark() {
    let root = temp_dir("reward-collision-watermark");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let snapshot = || RewardSnapshot {
        failures: vec![FailureHotspot {
            tool: "write".into(),
            fail_count: 2,
            top_reasons: vec!["comment block too dense".into()],
        }],
        failure_collisions: vec![FailureCollision {
            tool: "write".into(),
            target: "comment block too dense".into(),
            class: "comment block too dense".into(),
            count: 2,
        }],
        collision_peak: 2,
        ..Default::default()
    };
    dream.execute_dream(Some(snapshot()));
    dream.drain_pending(Duration::from_secs(5)).await;
    let first = *provider.calls.lock().expect("calls");
    assert!(first > 0, "the first collision burst reflects");
    dream.execute_dream(Some(snapshot()));
    dream.drain_pending(Duration::from_secs(5)).await;
    assert_eq!(
        *provider.calls.lock().expect("calls"),
        first,
        "the consumed peak does not re-arm the gate"
    );
    drop(remove_dir_all(&root));
}

/// run_dream_body called directly (not via execute_dream's spawn) so the
/// gcov instrumentation records the dream-said + debug-log lines that
/// fire-and-forget spawn hides from coverage. The spawn itself is a
/// tokio mechanism, not logic under test.
#[tokio::test]
async fn test_dream_body_runs_direct() {
    let root = temp_dir("dream-body-direct");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let reward = RewardSnapshot {
        retry_after_error: 2,
        ..Default::default()
    };
    Arc::clone(&dream)
        .run_dream_body(root.to_string_lossy().into_owned(), Some(reward), true)
        .await;
    let calls = *provider.calls.lock().expect("calls");
    assert!(calls > 0, "run_dream_body ran the forked agent directly");
    drop(remove_dir_all(&root));
}

/// A dream body that cannot claim its lock slot returns without running the
/// forked agent, so the store is never rewritten from a stale listing.
#[tokio::test]
async fn test_claim_skips_body() {
    let root = temp_dir("claim-skip");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let held = ConsolidationLock::new(&root);
    let _claim = held.try_acquire().expect("hold the dream slot");
    Arc::clone(&dream)
        .run_dream_body(root.to_string_lossy().into_owned(), None, false)
        .await;
    let calls = *provider.calls.lock().expect("calls");
    assert_eq!(calls, 0, "a dream whose slot is taken must not run");
    drop(remove_dir_all(&root));
}

/// A reward snapshot with only redundant clusters (no blind retries) does
/// NOT fire the reward-dream gate — the gate keys on retry_after_error
/// (agent decision), not redundant clusters (context loss is a different
/// signal, reported separately in the snapshot).
#[tokio::test]
async fn test_reward_skip_redundant_only() {
    let root = temp_dir("reward-redundant");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let reward = RewardSnapshot {
        redundant: vec![
            RedundantCluster {
                tool: "grep".into(),
                kind: RedundancyKind::CrossBatch,
                count: 3,
            },
            RedundantCluster {
                tool: "read".into(),
                kind: RedundancyKind::SameBatch,
                count: 2,
            },
        ],
        ..Default::default()
    };
    dream.execute_dream(Some(reward));
    dream.drain_pending(Duration::from_secs(5)).await;
    let calls = *provider.calls.lock().expect("calls");
    assert_eq!(calls, 0, "redundant-only snapshot must not fire the gate");
    drop(remove_dir_all(&root));
}

/// When the gate opens (no prior lock, fresh root, enough new memories),
/// the forked dream runs and writes through the shared provider, then
/// stamps the lock. Seeds five topic files so the memory-delta gate (the
/// base path: full interval plus a few new memories) passes.
#[tokio::test]
async fn test_gate_open_fires_stamps() {
    let root = temp_dir("open");
    let memory = Arc::new(FsMemory::new(root.clone()));
    // Seed five topic files so the memory-delta gate sees enough new
    // material to fire (last_at is 0 on a fresh root, so elapsed is huge).
    for i in 0..5 {
        write(root.join(format!("seed-{i}.md")), "body").unwrap();
    }
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    let (sink, recording) = RecordingChanges::new();
    dream.set_memory_changed_handler(sink.memory_changed_handler());
    dream.execute_dream(None);
    dream.drain_pending(Duration::from_secs(5)).await;
    assert_eq!(
        memory.written.lock().expect("w").len(),
        1,
        "forked dream wrote one memory"
    );
    assert!(
        root.join(LOCK_FILE).exists(),
        "lock fingerprinted on success"
    );
    // The dream touched one memory, so the sink fires one Consolidated notice.
    assert_eq!(
        recording.summaries(),
        vec![(1, MemoryChangeOrigin::AutoDream)],
        "a successful dream fires one Consolidated memory-saved notice"
    );
    drop(remove_dir_all(&root));
}

/// The memory-delta gate: a fresh root (elapsed is huge since last_at is 0)
/// with NO new memories does not fire — a quiet store does not pay a forked
/// LLM run to re-organize stable content. This is the divergence from a
/// pure time-gate (which would fire on elapsed alone).
#[tokio::test]
async fn test_gate_closed_when_quiet() {
    let root = temp_dir("no-new");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory.clone(), provider.clone() as Arc<dyn ModelProvider>);
    dream.execute_dream(None);
    dream.drain_pending(Duration::from_secs(1)).await;
    assert_eq!(
        memory.written.lock().expect("w").len(),
        0,
        "no new memories → no forked write"
    );
    drop(remove_dir_all(&root));
}

/// A provider with no filesystem root (empty memory_root) never fires a
/// dream — the gate no-ops before any stat on a non-existent path.
#[tokio::test]
async fn test_gate_noop_without_root() {
    struct InMemOnly;
    impl MemoryProvider for InMemOnly {
        fn write_in_scope(
            &self,
            _e: MemoryEntry,
            _scope: MemoryScope,
            _session_id: Option<&str>,
        ) -> Result<MemoryWriteOutcome, MemoryError> {
            Ok(MemoryWriteOutcome::Created)
        }
        // memory_root defaults to empty string
    }
    let ephemeral: Arc<dyn SessionLog> =
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("ok"));
    let dream = Arc::new(DreamRunner::new(
        ephemeral,
        provider,
        Arc::new(InMemOnly) as Arc<dyn MemoryProvider>,
        std::env::temp_dir(),
        RunnerConfig::default(),
    ));
    dream.execute_dream(None);
    dream.drain_pending(Duration::from_millis(100)).await;
    assert!(
        dream.in_flight.lock().expect("in_flight").is_empty(),
        "no spawn when memory_root is empty"
    );
}

/// Coalesce: a second execute_dream while the first is in flight drops
/// (no second fork). Deterministic — arms in_progress manually.
#[tokio::test]
async fn test_execute_dream_coalesces_flight() {
    let root = temp_dir("coalesce");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider = Arc::new(DreamProvider {
        calls: StdMutex::new(0),
    });
    let (dream, _) = dream_runner(memory, provider as Arc<dyn ModelProvider>);
    *dream.in_progress.lock().expect("in_progress") = true;
    let before = dream.in_flight.lock().expect("in_flight").len();
    dream.execute_dream(None);
    assert_eq!(
        dream.in_flight.lock().expect("in_flight").len(),
        before,
        "no spawn while a dream is in flight"
    );
    drop(remove_dir_all(&root));
}

/// A memory whose list_memories panics — drives the InProgressGuard path
/// (a panic in run_dream_body must reset in_progress, not wedge it).
struct PanickingMemory {
    root: PathBuf,
}
impl MemoryProvider for PanickingMemory {
    fn write_in_scope(
        &self,
        _e: MemoryEntry,
        _scope: MemoryScope,
        _session_id: Option<&str>,
    ) -> Result<MemoryWriteOutcome, MemoryError> {
        Ok(MemoryWriteOutcome::Created)
    }
    fn memory_root(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }
    fn list_memories(&self) -> Vec<MemorySummary> {
        panic!("list_memories crashed — drives the in-progress guard");
    }
}

/// A panic in run_dream_body (here: list_memories panics) must reset
/// in_progress via the Drop guard, not wedge it true forever (which would
/// permanently block every subsequent dream at the coalesce check).
#[tokio::test]
async fn test_panic_resets_in_progress() {
    let root = temp_dir("panic-guard");
    let memory = Arc::new(PanickingMemory { root: root.clone() });
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("ok"));
    let ephemeral: Arc<dyn SessionLog> =
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let dream = Arc::new(DreamRunner::new(
        ephemeral,
        provider,
        memory as Arc<dyn MemoryProvider>,
        std::env::temp_dir(),
        RunnerConfig::default(),
    ));
    dream.execute_dream(None);
    // The spawned task panics in list_memories. Drain waits for the handle
    // to resolve (JoinError from the panic). The guard's Drop ran during
    // the unwinding, so in_progress is false now.
    dream.drain_pending(Duration::from_secs(5)).await;
    assert!(
        !*dream.in_progress.lock().expect("in_progress"),
        "in_progress must reset after a panic (Drop guard)"
    );
    drop(remove_dir_all(&root));
}

#[test]
fn test_dream_reports_memory_operations() {
    let root = temp_dir("emit-changes");
    let memory = Arc::new(FsMemory::new(root.clone()));
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("ok"));
    let (dream, _) = dream_runner(memory, provider);
    let (events, recording) = RecordingChanges::new();
    dream.set_memory_changed_handler(events.memory_changed_handler());
    dream.emit_changes(vec![
        MemoryChange {
            key: "stored-key".into(),
            operation: MemoryOperation::Created,
            scope: MemoryScope::Auto,
        },
        MemoryChange {
            key: "deleted-key".into(),
            operation: MemoryOperation::Deleted,
            scope: MemoryScope::Auto,
        },
    ]);
    let events = recording.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].origin, MemoryChangeOrigin::AutoDream);
    assert_eq!(
        events[0].changes,
        vec![
            MemoryChange {
                key: "stored-key".into(),
                operation: MemoryOperation::Created,
                scope: MemoryScope::Auto,
            },
            MemoryChange {
                key: "deleted-key".into(),
                operation: MemoryOperation::Deleted,
                scope: MemoryScope::Auto,
            },
        ]
    );
    drop(remove_dir_all(&root));
}

#[tokio::test]
async fn test_dream_pins_save_scope() {
    let root = temp_dir("pin-scope");
    let user_root = root.join("user");
    let project_root = root.join("project");
    let auto_root = root.join("auto");
    create_dir_all(&user_root).unwrap();
    create_dir_all(&project_root).unwrap();
    create_dir_all(&auto_root).unwrap();
    let memory: Arc<dyn MemoryProvider> = Arc::new(MarkdownMemoryProvider::new_multi(vec![
        user_root,
        project_root,
        auto_root.clone(),
    ]));
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let recorder = Arc::new(MutationLog::new());
    let runner = build_forked_dream_runner(
        store,
        Arc::new(FakeProvider::new(vec![])),
        memory.clone(),
        &root,
        RunnerConfig::default(),
        recorder,
    );
    let defs = runner.tools().tool_defs();
    let save_def = defs
        .iter()
        .find(|d| d.name == "memory_write")
        .expect("dream registers memory_write");
    let props = save_def.input_schema["properties"].as_object().unwrap();
    assert!(
        !props.contains_key("scope"),
        "the pinned dream tool offers no scope choice: {save_def:?}"
    );
    assert!(
        !props.contains_key("evidence"),
        "the dream owns no conversation window, so no evidence is demanded: {save_def:?}"
    );

    let tool = MemoryWriteTool::new(memory.clone())
        .with_origin(MemoryOrigin::Dream)
        .with_pinned_scope(MemoryScope::Auto);
    let input = serde_json::json!({
        "key": "dream-consolidated",
        "description": "consolidated by the dream",
        "type": "feedback",
        "content": "rule body",
        "scope": "user",
    });
    let outcome = tool.execute(ToolCtx::new("dream-pin-test"), input).await;
    assert!(outcome.is_ok(), "{outcome:?}");
    let listing = memory.list_memories();
    let entry = listing
        .iter()
        .find(|s| s.key == "dream-consolidated")
        .expect("dream write landed");
    assert_eq!(
        entry.scope,
        MemoryScope::Auto,
        "a smuggled scope never overrides the pin"
    );

    // A refresh of a key already living in the project root routes into
    // that root in place: writing it into the pinned auto root would shadow
    // the explicit entry by newest-mtime and lose the refresh.
    memory
        .write_in_scope(
            MemoryEntry::new(
                "promoted-rule",
                "explicit project entry body",
                MemoryType::Feedback,
            )
            .with_origin(MemoryOrigin::PrimaryAgent),
            MemoryScope::Project,
            None,
        )
        .expect("seed the project copy");
    let refresh = serde_json::json!({
        "key": "promoted-rule",
        "description": "consolidated refresh",
        "type": "feedback",
        "content": "refreshed rule body",
    });
    let refresh_outcome = tool
        .execute(ToolCtx::new("dream-refresh-test"), refresh)
        .await;
    assert!(refresh_outcome.is_ok(), "{refresh_outcome:?}");
    let refreshed = memory.show_memory("promoted-rule").expect("entry readable");
    assert_eq!(
        refreshed.content, "refreshed rule body",
        "the refresh lands in the project root, not a competing auto copy"
    );
    assert!(
        !auto_root.join("promoted-rule.md").exists(),
        "no shadow copy in the auto root"
    );
    drop(remove_dir_all(&root));
}
