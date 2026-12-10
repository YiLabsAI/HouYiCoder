//! Live integration test: drives the real agent loop against the real LLM
//! (DashScope qwen3.7-max via .env). Ignored by default so make check never
//! hits the network. Run the ignored live-agent integration test with .env
//! sourced (see the Makefile / CI for the exact cargo invocation).

#![allow(clippy::unwrap_in_result)]

use std::fs::create_dir_all;
use std::process::id;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use houyicoder_api::provider::ModelProvider;
use houyicoder_client::{Client, InProcTransport};
use houyicoder_core::SessionId;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{RunOutcome, Runner, ToolRegistry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::ModeGate;
use houyicoder_permission::PermissionMode;
use houyicoder_protocol::frontend::run::{ApprovalDecision, ApprovalScope};
use houyicoder_provider::OpenAiCompatibleProvider;
use houyicoder_service::composition::BuildRunnerOptions;
use houyicoder_service::composition::build_runner;
use houyicoder_service::server::EventSequencer;
use houyicoder_service::server::{FrameCarrier, Server};
use houyicoder_session::SessionStore;
use houyicoder_tui::agent_message::SessionMessage;
use houyicoder_tui::composition::FrontendStartup;
use houyicoder_tui::composition::SessionHandoff;
use houyicoder_tui::composition::build_app;
use houyicoder_tui::composition::shared_runtime;
use houyicoder_tui::records::TranscriptLine;
use houyicoder_tui::state::App;
use std::env::temp_dir;
use std::env::var;
use std::thread::sleep;
use tokio::runtime::Builder;

/// Pair an in-memory server + client around a runner, mirroring the CLI
/// composition root: install the event sequencer, stream response events
/// onto the wire, Arc the runner, spawn the server, and return the shared
/// runner + un-connected client.
fn pair_inproc(
    mut runner: Runner,
    session: SessionId,
    gate: Arc<houyicoder_permission::DefaultModeGate>,
    _agent_tx: Sender<SessionMessage>,
) -> (Arc<Runner>, Client) {
    let (c2s_tx, c2s_rx) = futures::channel::mpsc::channel(16);
    let (s2c_tx, s2c_rx) = futures::channel::mpsc::channel(16);
    let event_sequencer = EventSequencer::new();
    event_sequencer.install_on(&mut runner);
    let runner = Arc::new(runner);
    let server_io = FrameCarrier::new(s2c_tx, c2s_rx);
    // The server takes the composition's gate so wire mode/rule writes reach
    // the gate the GuardedTool wrappers actually use.
    let gate_dyn: Arc<dyn ModeGate> = gate;
    let server =
        Server::new_with_event_sequencer(runner.clone(), session, gate_dyn, event_sequencer);
    let runtime = shared_runtime();
    runtime.spawn(async move {
        let _serve = server.serve(server_io).await;
    });
    let transport = InProcTransport::from_halves(c2s_tx, s2c_rx);
    (runner, Client::new(Box::new(transport)))
}

/// Poll the app's agent channel until the in-flight run lands (agent_busy
/// flips false) or the timeout expires. Returns true when a message landed.
fn drain(app: &mut App, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        app.poll_agent();
        if !app.agent_busy() {
            return true;
        }
        sleep(Duration::from_millis(50));
    }
    false
}

/// Wire an app whose runner is backed by the real .env provider and the real
/// mac sandbox + bash/read/write tools, so a live model can actually call tools.
/// When manual is true the gate starts in Manual mode so destructive tools
/// (bash) raise an approval card instead of auto-running — the
/// live_bash_tool_roundtrip spine needs that HITL pause; the chat-reply test
/// stays Auto (no tool call, no approval).
fn live_app_with_tools(manual: bool) -> App {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let home = temp_dir().join(format!("houyi-live-home-{}-{n}", id()));
    create_dir_all(&home).expect("temp home");
    let mut options = BuildRunnerOptions::default();
    options.home = Some(home);
    let bundle = build_runner(options);
    let runner = bundle.runner;
    let session = bundle.session;
    let gate = bundle.gate;
    if manual {
        // set_mode is on the ModeGate trait (&self), and the same Arc is
        // shared by the server + the runner's GuardedTool wrappers, so one
        // call flips both — before pair_inproc moves the gate into the server.
        ModeGate::set_mode(
            &*gate,
            PermissionMode::Manual,
            "live_bash_tool_roundtrip needs HITL approval",
        );
    }
    let wire_session = houyicoder_protocol::frontend::SessionId(session.to_string());
    let (tx, rx) = channel::<SessionMessage>();
    let (runner, client) = pair_inproc(runner, session, gate, tx.clone());
    drop(runner); // server owns the runner; the TUI holds no engine handle.
    build_app(
        SessionHandoff {
            client,
            agent_tx: tx,
            agent_rx: rx,
            session: wire_session,
            model: houyicoder_config::resolve_model(),
            trajectory_log: None,
            export_log: None,
            snapshot: None,
            session_catalog: None,
        },
        FrontendStartup {
            skip_login: false,
            startup_warnings: Vec::new(),
            history_path: temp_dir().join("houyi-history-live-test.jsonl"),
        },
    )
}

#[test]
#[ignore]
fn test_live_bash_tool_roundtrip() {
    // Proves the full spine with a real model: qwen3.7-max must emit a bash
    // tool_call our provider parses, the runner raises Interruption for HITL,
    // approval + resume drives the sandbox, and the model reports the result.
    let mut app = live_app_with_tools(true);
    assert!(app.has_connection(), "carrier must be wired");
    app.spawn_run(
        "Use the bash tool to run the command: echo hello-from-tool. \
         Then reply with exactly the text it printed."
            .into(),
    );
    // Reasoning models can take a while on the first turn.
    assert!(
        drain(&mut app, 90_000),
        "agent did not produce a tool call within 90s"
    );
    assert!(
        app.approval().is_some(),
        "expected an approval popup (model should call bash), got: {:?}",
        app.transcript()
            .iter()
            .map(|l| l.render())
            .collect::<Vec<_>>()
    );
    let tool = app.approval().unwrap().tool.clone();
    assert!(
        tool.contains("bash") || tool == "bash",
        "approval tool should be bash, got {tool}"
    );
    // Approve the current approval (one decision for its call_id) and resume;
    // the sandbox runs, the result feeds back, the model emits a final answer.
    let call_id = app.approval().unwrap().call_id.clone();
    app.resolve_current_approval(ApprovalDecision {
        call_id,
        approved: true,
        updated_input: None,
        scope: ApprovalScope::Once,
        auto: false,
    });
    assert!(
        drain(&mut app, 90_000),
        "agent did not finish after resume within 90s"
    );
    let transcript = app
        .transcript()
        .iter()
        .map(|l| l.render())
        .collect::<Vec<_>>()
        .join("\n");
    println!("{transcript}");
    assert!(
        transcript.contains("hello-from-tool"),
        "transcript should carry the echoed tool output: {transcript}"
    );
}

#[test]
#[ignore]
fn test_chat_replies_to_greeting() {
    if var("DASHSCOPE_API_KEY").is_err() {
        eprintln!("skip: DASHSCOPE_API_KEY not set");
        return;
    }
    let mut app = live_app_with_tools(false);
    assert!(app.has_connection(), "carrier must be wired");
    app.spawn_run("say hello in one short sentence".into());
    assert!(drain(&mut app, 30_000), "agent did not reply within 30s");
    let has_reply = app
        .transcript()
        .iter()
        .any(|l| matches!(l, TranscriptLine::Agent(s) if !s.is_empty()));
    assert!(has_reply, "transcript should carry a real agent reply");
    let is_stub = app
        .transcript()
        .iter()
        .any(|l| matches!(l, TranscriptLine::Agent(s) if s.contains("stub mode")));
    assert!(!is_stub, "should not be the stub fallback reply");
    println!(
        "transcript rows: {}",
        app.transcript()
            .iter()
            .map(|l| l.render())
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
#[ignore]
fn test_live_provider_returns_text() {
    if var("DASHSCOPE_API_KEY").is_err() {
        eprintln!("skip: DASHSCOPE_API_KEY not set");
        return;
    }
    let key = var("DASHSCOPE_API_KEY").unwrap();
    let base = var("DASHSCOPE_BASE_URL").unwrap_or_default();
    let model = houyicoder_config::resolve_model();
    let provider: Arc<dyn ModelProvider> = Arc::new(OpenAiCompatibleProvider::new(base, key));
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = Arc::new(Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            model,
            instructions: "you are a test agent".into(),
            max_turns: 3,
            ..RunnerConfig::default()
        },
    ));
    let session = SessionId::new();
    let rt = Builder::new_current_thread().enable_all().build().unwrap();
    let result = rt
        .block_on(async move { runner.run(session, "say hi".into()).await })
        .expect("run succeeds");
    match result.outcome {
        RunOutcome::FinalOutput(t) => {
            assert!(!t.is_empty(), "reply text should be non-empty");
            println!("real LLM reply: {t}");
        }
        other => panic!("expected FinalOutput, got {other:?}"),
    }
}
