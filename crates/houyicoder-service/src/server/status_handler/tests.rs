//! Tests for the status snapshot's carried fields.

use super::*;
use crate::composition::test_state::UnfencedGuard;
use houyicoder_api::sandbox::SandboxSession;
use houyicoder_async::PFut;
use houyicoder_context::{
    EventId, ExecConfig, ExecResult, NameSource, PermissionVerdict, PromptCoverage, PromptRecord,
    RecapSource, RecapUsage, RunCompletionStatus, SandboxError, SessionDescriptor,
    SessionDescriptorStore, SessionEvent, SessionId, SessionLogEntry, SessionProvenance,
};
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::ToolRegistry;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_memory::{InMemoryBackend, InMemoryDescriptorStore};
use houyicoder_permission::DefaultModeGate;
use houyicoder_provider::FakeProvider;
use houyicoder_provider::ProviderFacts;
use houyicoder_sandbox::is_unfenced;
use houyicoder_session::SessionStore;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::path::{Path, PathBuf};
use std::process::id;
use std::sync::Arc;

/// The snapshot reports the endpoint the provider was built from, not a fresh
/// environment resolution. The two disagree whenever the settings file pins an
/// endpoint, which is the case that used to make this field name a host the
/// session never contacted.
#[test]
fn test_snapshot_reports_carried_endpoint() {
    let root = temp_dir().join(format!("status-endpoint-{}-{}", id(), line!()));
    drop(remove_dir_all(&root));
    create_dir_all(&root).expect("mkdir root");
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let carried = ProviderFacts {
        base_url: "https://team-gateway.example/compatible-mode/v1".into(),
        key_origin: Some("keychain houyicoder/dashscope-team".into()),
    };
    let server = Server::new(
        runner_over(log),
        SessionId::new(),
        Arc::new(DefaultModeGate::new()),
    )
    .with_provider_facts(carried.clone());
    let snapshot = server.build_status_snapshot();
    assert_eq!(
        snapshot.base_url, carried.base_url,
        "the carried endpoint is what /status reports"
    );
    assert_eq!(snapshot.auth_token_source, carried.key_origin);
    remove_dir_all(&root).ok();
}

fn record(text: &str) -> PromptRecord {
    PromptRecord {
        text: text.into(),
        event_id: EventId::new(),
    }
}

fn blank_descriptor() -> SessionDescriptor {
    SessionDescriptor {
        name: None,
        name_source: NameSource::Auto,
        cwd: "/work/repo".into(),
        model: "test".into(),
        provenance: SessionProvenance::Fresh,
        version: "test".into(),
        created_at: 1000,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        prompt_coverage: PromptCoverage::Complete,
    }
}

fn seed(
    session: SessionId,
    edit: impl FnOnce(&mut SessionDescriptor),
) -> Arc<dyn SessionDescriptorStore> {
    let store: Arc<dyn SessionDescriptorStore> = Arc::new(InMemoryDescriptorStore::new());
    let mut descriptor = blank_descriptor();
    edit(&mut descriptor);
    store
        .write_descriptor(session, &descriptor)
        .expect("seed descriptor");
    store
}

fn runner_over(log: Arc<SessionStore>) -> Arc<Runner> {
    Arc::new(Runner::new(
        log,
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            ..RunnerConfig::default()
        },
    ))
}

/// A sandbox session with a fixed fence state and backend label, so status
/// tests read the label path without depending on the host platform.
struct LabelSandbox {
    status: FenceStatus,
    label: &'static str,
}

impl SandboxSession for LabelSandbox {
    fn exec_with_config(
        &self,
        _command: &str,
        _config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        Box::pin(async move {
            Err(SandboxError::Unsupported(
                "no execution in this stub".into(),
            ))
        })
    }

    fn workspace_root(&self) -> Arc<Path> {
        Arc::from(PathBuf::from("/work/repo"))
    }

    fn fence_status(&self) -> FenceStatus {
        self.status.clone()
    }

    fn backend_label(&self) -> &'static str {
        self.label
    }
}

#[test]
fn test_snapshot_reports_enforced_sandbox() {
    let _guard = UnfencedGuard::hold();
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let server = Server::new(
        runner_over(log),
        SessionId::new(),
        Arc::new(DefaultModeGate::new()),
    )
    .with_session(Arc::new(LabelSandbox {
        status: FenceStatus::Enforced,
        label: "linux-landlock",
    }));
    assert_eq!(
        server.build_status_snapshot().sandbox.as_deref(),
        Some("linux-landlock"),
        "an enforced fence reports its backend label"
    );
}

#[test]
fn test_snapshot_reports_disabled_sandbox() {
    let _guard = UnfencedGuard::hold();
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let server = Server::new(
        runner_over(log),
        SessionId::new(),
        Arc::new(DefaultModeGate::new()),
    )
    .with_session(Arc::new(LabelSandbox {
        status: FenceStatus::NotEnforced,
        label: "mac-seatbelt",
    }));
    assert_eq!(
        server.build_status_snapshot().sandbox.as_deref(),
        Some("off (no-sandbox)"),
        "a fence that is not enforced reports the disabled label"
    );
}

#[test]
fn test_snapshot_reports_unfenced_global() {
    let _guard = UnfencedGuard::set(true);
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let server = Server::new(
        runner_over(log),
        SessionId::new(),
        Arc::new(DefaultModeGate::new()),
    );
    assert_eq!(
        server.build_status_snapshot().sandbox.as_deref(),
        Some("off (no-sandbox)"),
        "the global unfenced switch reports the disabled label"
    );
}

#[test]
fn test_snapshot_omits_absent_sandbox() {
    let _guard = UnfencedGuard::hold();
    let expected = is_unfenced().then_some("off (no-sandbox)");
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let server = Server::new(
        runner_over(log),
        SessionId::new(),
        Arc::new(DefaultModeGate::new()),
    );
    assert_eq!(
        server.build_status_snapshot().sandbox.as_deref(),
        expected,
        "a server with no sandbox state leaves the frontend label alone unless the global switch is set"
    );
}

async fn append_input(log: &SessionStore, session: SessionId, text: &str) {
    log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput { text: text.into() },
    })
    .await
    .expect("append input");
}

/// A descriptor that carries prompts titles its session from them. The log
/// here is empty, so a snapshot that still read it would report no name: the
/// prompts on the record are the only source the assertion accepts.
#[test]
fn test_snapshot_titles_from_record() {
    let session = SessionId::new();
    let store = seed(session, |descriptor| {
        descriptor.first_prompt = Some(record("research demo repo"));
        descriptor.last_prompt = Some(record("wire the cache table"));
    });
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let server = Server::new(runner_over(log), session, Arc::new(DefaultModeGate::new()))
        .with_descriptor_store(store);
    let snapshot = server.build_status_snapshot();
    let name = snapshot.descriptor.and_then(|descriptor| descriptor.name);
    assert_eq!(
        name.as_deref(),
        Some("wire the cache table"),
        "the newest prompt on the record is the name status reports"
    );
}

/// A name nobody chose says nothing about the work, so it does not outrank
/// the prompts: status titles the session by the same rule the resume listing
/// applies, and the derived name never reaches the screen.
#[test]
fn test_snapshot_ignores_auto_name() {
    let session = SessionId::new();
    let store = seed(session, |descriptor| {
        descriptor.name = Some("hello-there".into());
        descriptor.name_source = NameSource::Auto;
        descriptor.first_prompt = Some(record("research demo repo"));
        descriptor.last_prompt = Some(record("wire the cache table"));
    });
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let server = Server::new(runner_over(log), session, Arc::new(DefaultModeGate::new()))
        .with_descriptor_store(store);
    let snapshot = server.build_status_snapshot();
    assert_eq!(
        snapshot.descriptor.and_then(|descriptor| descriptor.name),
        Some("wire the cache table".to_string()),
        "a name nobody chose must not hide the prompt that names the work"
    );
}

/// Status answers from the record alone. A record written before prompts were
/// recorded states no title until the background migration fills it, and the
/// poll that runs meanwhile opens no log: the task its log holds is not read
/// here, so it cannot name the session.
#[tokio::test]
async fn test_snapshot_reads_record_only() {
    let session = SessionId::new();
    let store = seed(session, |_unused| {});
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    append_input(&log, session, "research demo repo").await;
    let server = Server::new(runner_over(log), session, Arc::new(DefaultModeGate::new()))
        .with_descriptor_store(store);
    let snapshot = server.build_status_snapshot();
    assert_eq!(
        snapshot.descriptor.and_then(|descriptor| descriptor.name),
        None,
        "a record with no prompt states no title, whatever its log holds"
    );
}

/// A recap spends between turns. Its account belongs to the session's total,
/// so the figures a reader compares against the recap row already hold it.
#[tokio::test]
async fn test_snapshot_totals_include_recap() {
    let session = SessionId::new();
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::AwayRecap {
            text: "the parser is half converted".into(),
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "small-1".into(),
            usage: Some(RecapUsage {
                input_tokens: Some(400),
                output_tokens: Some(40),
                cache_read_input_tokens: None,
                cache_write_input_tokens: None,
                duration_ms: Some(900),
            }),
        },
    })
    .await
    .expect("append recap");
    let server = Server::new(runner_over(log), session, Arc::new(DefaultModeGate::new()));
    let snapshot = server.build_status_snapshot();
    assert_eq!(
        snapshot.cumulative_usage.input_tokens, 400,
        "the recap's input is inside the total its row says includes it"
    );
    assert_eq!(snapshot.cumulative_usage.output_tokens, 40);
}

/// A name the user chose outranks anything the prompts say, so renaming is
/// never undone by a later status poll.
#[test]
fn test_snapshot_keeps_user_name() {
    let session = SessionId::new();
    let store = seed(session, |descriptor| {
        descriptor.name = Some("cache work".into());
        descriptor.name_source = NameSource::User;
        descriptor.last_prompt = Some(record("wire the cache table"));
    });
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let server = Server::new(runner_over(log), session, Arc::new(DefaultModeGate::new()))
        .with_descriptor_store(store);
    let snapshot = server.build_status_snapshot();
    assert_eq!(
        snapshot.descriptor.and_then(|descriptor| descriptor.name),
        Some("cache work".to_string()),
        "the name the user chose is the name status reports"
    );
}

/// The audit rows read the durable log, not the runner's live counters: this
/// runner never drove a turn, so a snapshot built after a reopen still reports
/// the calls, failures, approvals, and turn outcomes the log holds.
#[tokio::test]
async fn test_snapshot_reports_session_audit() {
    let session = SessionId::new();
    let log = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let entries = [
        SessionEvent::UserInput {
            text: "run the tests".into(),
        },
        SessionEvent::PermissionAsked {
            call_id: "c1".into(),
            tool: "bash".into(),
            tier: None,
        },
        SessionEvent::PermissionDecision {
            call_id: "c1".into(),
            tool: "bash".into(),
            verdict: PermissionVerdict::Approved,
            scope: "session".into(),
            validator: None,
            reason: None,
            tier: None,
            resolution: None,
        },
        SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "bash".into(),
            input: serde_json::json!({ "command": "cargo test" }),
        },
        SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: serde_json::json!({ "error": "exit code 1" }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        },
        // A call whose turn ended before its result arrived. It is a call
        // with no known result, not a success.
        SessionEvent::ToolCall {
            call_id: "c2".into(),
            tool: "bash".into(),
            input: serde_json::json!({ "command": "cargo build" }),
        },
        SessionEvent::ToolCall {
            call_id: "c3".into(),
            tool: "bash".into(),
            input: serde_json::json!({ "command": "cargo fmt" }),
        },
        SessionEvent::ToolResult {
            call_id: "c3".into(),
            output: serde_json::json!({ "ok": true }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        },
        SessionEvent::RunCompleted {
            ms: Some(20),
            outcome: Some(RunCompletionStatus::Completed),
            reasoning_ms: None,
            completed_at_ms: None,
        },
    ];
    for event in entries {
        log.append(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event,
        })
        .await
        .expect("append audit event");
    }
    let server = Server::new(runner_over(log), session, Arc::new(DefaultModeGate::new()));
    let snapshot = server.build_status_snapshot();
    assert_eq!(snapshot.session_audit.approvals.cards, 1);
    assert_eq!(snapshot.session_audit.approvals.approved_session, 1);
    assert_eq!(snapshot.session_audit.approvals.unknown_outcome, 0);
    assert_eq!(snapshot.session_audit.turns.completed, 1);
    assert_eq!(snapshot.tool_calls, 3, "the calls are counted from the log");
    assert_eq!(snapshot.tool_errors, 1);
    assert_eq!(
        snapshot.tool_success, 1,
        "only the call whose result came back clean is a success"
    );
}
