//! Integration tests for user turn execution, message polling, and
//! reverse-request approval handling against a paired in-memory server.
use super::startup::StartupBatch;
use super::*;
use crate::agent_message::SessionMessage;
use crate::agent_message::{ServerEvent, ServerRequest, ServerResponse};
use crate::composition;
use crate::pending_prompt::PendingPrompt;
use crate::records::TranscriptLine;
use crate::session::SessionConnection;
use crate::state::Pane;
use crate::state::Screen;
use crate::state::enums::LiveBlock;
use crate::test_harness::connect_session;
use crate::test_harness::pair_server;
use crate::test_harness::render_text;
use crate::transcript::SequencedFrame;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_core::SessionId;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{Runner, ToolRegistry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_permission::GuardedTool;
use houyicoder_permission::PermissionMode;
use houyicoder_protocol::acpx::{AcpxMethod, AcpxNotification};
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::envelope::{DurableEventId, EventSeq};
use houyicoder_protocol::extension::ENTITLEMENT_TOOL;
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::frontend::SessionId as WireSessionId;
use houyicoder_protocol::frontend::SlashCommand;
use houyicoder_protocol::frontend::memory::MemorySummaryEntry;
use houyicoder_protocol::frontend::memory::MemoryToggleWhich;
use houyicoder_protocol::frontend::run::DelegationSource;
use houyicoder_protocol::frontend::run::StopReason;
use houyicoder_protocol::frontend::run::{ApprovalDecision, ApprovalRequest, ApprovalScope};
use houyicoder_protocol::frontend::run::{ContentBlock, RunError, RunOutcome, RunResult};
use houyicoder_protocol::frontend::session_update::{
    ContentChunk, SessionUpdate, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use houyicoder_protocol::frontend::status::StatusSnapshot;
use houyicoder_protocol::frontend::trust::TrustPrompt;
use houyicoder_protocol::llm::Usage;
use houyicoder_protocol::llm::{CompletionResponse, OutputItem};
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
use std::env::temp_dir;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread::sleep;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::Notify;
fn user_msg(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::UserMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}
fn agent_msg(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::AgentMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

/// Wire an App to a scripted provider + a paired in-memory server/client, so
/// the real runner.run path is driven end-to-end over the wire without a
/// network. tools lets the test register approval-requiring tools. Matches the
/// production composition root: the runner is shared (Arc) between the server
/// task and the TUI, and the driver task owns the client.
pub(crate) fn app_with_provider(provider: Arc<dyn ModelProvider>, tools: ToolRegistry) -> App {
    app_with_provider_and_tx(provider, tools).0
}

pub(crate) fn app_with_provider_and_tx(
    provider: Arc<dyn ModelProvider>,
    tools: ToolRegistry,
) -> (App, mpsc::Sender<SessionMessage>) {
    // Attach the append-notify to the store (production wiring): without it
    // the store never wakes the server's mid-run drain, so every event
    // (frames + QueuedInputCommitted) would land only post-resolve and a mid-run
    // chain test would see the whole run as one end-of-run batch.
    let append_notify = Arc::new(Notify::new());
    let store = Arc::new(
        SessionStore::new(Box::new(InMemoryBackend::new()))
            .with_append_notify(append_notify.clone()),
    );
    let session = SessionId::new();
    let wire_session = WireSessionId(session.to_string());
    let runner = Runner::new(
        store,
        provider,
        tools,
        RunnerConfig {
            model: "test".into(),
            instructions: "you are a test agent".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let gate = Arc::new(DefaultModeGate::new());
    let (client, startup_warnings) = pair_server(runner, session, gate, append_notify);
    let app = composition::build_app(
        composition::SessionHandoff {
            client,
            agent_tx: tx.clone(),
            agent_rx: rx,
            session: wire_session,
            model: "test-model".to_string(),
            trajectory_log: None,
            export_log: None,
            snapshot: None,
            session_catalog: None,
        },
        composition::FrontendStartup {
            skip_login: false,
            startup_warnings,
            history_path: temp_dir().join("houyi-history-rc-test.jsonl"),
        },
    );
    (app, tx)
}

/// A guarded tool that requires approval, for the Interruption path.
pub(crate) struct Guarded;
impl Tool for Guarded {
    fn name(&self) -> &str {
        "guarded"
    }
    fn description(&self) -> &str {
        "needs approval"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async move { Ok(input) })
    }
    fn requires_approval(&self) -> bool {
        true
    }
}

/// A destructive tool that records whether it ran, wrapped in a GuardedTool
/// so the real runner exercises the mode gate end-to-end (both Manual and Auto
/// pause for approval on a tool that declares it needs approval). Follows the
/// shape of the real bash/edit tools (destructive + requires approval).
struct BoomTool {
    ran: Mutex<bool>,
}
impl BoomTool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ran: Mutex::new(false),
        })
    }
    fn ran(&self) -> bool {
        *self.ran.lock().expect("boom mutex")
    }
}
impl Tool for BoomTool {
    fn name(&self) -> &str {
        "boom"
    }
    fn description(&self) -> &str {
        "destructive test tool"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        *self.ran.lock().expect("boom mutex") = true;
        Box::pin(async move { Ok(input) })
    }
    fn is_destructive(&self) -> bool {
        true
    }
    fn requires_approval(&self) -> bool {
        true
    }
}

/// Wire a BoomTool wrapped in a GuardedTool under the given mode, so the
/// real runner drives the gate. Returns the app (ready to spawn) and the
/// shared BoomTool handle to inspect whether execute ran.
fn app_with_guarded_tool(
    mode: PermissionMode,
    responses: Vec<CompletionResponse>,
) -> (App, Arc<BoomTool>) {
    let boom = BoomTool::new();
    let gate: Arc<dyn houyicoder_permission::ModeGate> = Arc::new(DefaultModeGate::with_mode(mode));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(GuardedTool::new(boom.clone(), gate)));
    let provider = Arc::new(FakeProvider::new(responses));
    (app_with_provider(provider, tools), boom)
}

/// One scripted ToolCall for "boom" then a final text reply.
fn boom_call_then_reply() -> Vec<CompletionResponse> {
    vec![
        CompletionResponse {
            output: vec![OutputItem::ToolCall {
                id: "c1".into(),
                name: "boom".into(),
                input: serde_json::json!({}),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        },
        CompletionResponse {
            output: vec![OutputItem::Text {
                text: "done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        },
    ]
}

#[test]
fn test_guarded_tool_manual_raises() {
    // Manual: boom needs approval -> Ask -> runner pauses with Interruption; popup shows, tool not run.
    let (mut app, boom) = app_with_guarded_tool(PermissionMode::Manual, boom_call_then_reply());
    app.spawn_run("go".into());
    let mut raised = false;
    for _ in 0..200 {
        app.poll_agent();
        if app.approval().is_some() {
            raised = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(raised, "Manual should raise an approval popup");
    assert!(!boom.ran(), "the tool must not run before approval");
}

#[test]
fn test_guarded_tool_auto_raises() {
    // Auto mode still gates a tool that declares it needs approval: boom ->
    // Ask -> requires_approval true -> the runner pauses with an Interruption;
    // the popup shows, the tool has not run yet.
    let (mut app, boom) = app_with_guarded_tool(PermissionMode::Auto, boom_call_then_reply());
    app.spawn_run("go".into());
    let mut raised = false;
    for _ in 0..200 {
        app.poll_agent();
        if app.approval().is_some() {
            raised = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(raised, "Auto should raise an approval popup");
    assert!(!boom.ran(), "the tool must not run before approval");
}

/// Cross-layer end-to-end regression gate (verify charter pillar 4): the
/// approval dispatch must cross the TUI to core to GuardedTool boundary and
/// actually execute the tool after a human Yes, not merely send a decision
/// and stop. This wires the real GuardedTool with the Default gate (not the
/// bare Guarded stub whose execute returns Ok), raises the popup, then
/// approves and asserts the inner tool ran and no approval-required error was
/// fed back as a result.
///
/// Was red before execute_authorized landed (a one-shot Yes sent an
/// approve decision but apply_decisions called plain execute, whose gate
/// re-check still saw Ask and returned the tool-requires-approval error, so
/// the tool never ran). Now green via execute_authorized, which honors the
/// human Yes (Ask proceeds) while a Deny still blocks. Keep this as the
/// regression gate for that path.
#[test]
fn test_approve_yes_executes_tool() {
    let (mut app, boom) = app_with_guarded_tool(PermissionMode::Manual, boom_call_then_reply());
    app.spawn_run("go".into());
    let mut raised = false;
    for _ in 0..200 {
        app.poll_agent();
        if app.approval().is_some() {
            raised = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(raised, "Manual should raise an approval popup");

    // Approve THIS call (one-shot Yes) — the focused=0 path the user picks.
    let call_id = app.approval().unwrap().call_id.clone();
    app.resolve_current_approval(ApprovalDecision {
        call_id,
        approved: true,
        updated_input: None,
        scope: ApprovalScope::Once,
        auto: false,
    });

    let mut completed = false;
    for _ in 0..200 {
        app.poll_agent();
        if !app.agent_busy() && !app.reverse_request_in_flight() {
            completed = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(completed, "resume should complete after approval");

    // Hard assertions on terminal side effects, not dispatch shape.
    assert!(
        boom.ran(),
        "the tool MUST actually execute after a human Yes"
    );
    let leaked_error = app.sessions.current.transcript.iter().any(|l| match l {
        TranscriptLine::Tool { body, .. } => body.contains("tool requires approval"),
        _ => false,
    });
    assert!(
        !leaked_error,
        "the guarded-tool re-check error must not leak as the tool result"
    );
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::Agent(s) if s == "done"
    )));
}

/// Cross-layer negative path: a human reject must NOT execute the tool, and
/// the rejected-by-user error must feed back as the tool result so the model
/// can self-correct. Same real-GuardedTool wiring as the approve test so this
/// is a terminal-side-effect assertion, not a dispatch-shape one.
#[test]
fn test_reject_does_not_execute() {
    let (mut app, boom) = app_with_guarded_tool(PermissionMode::Manual, boom_call_then_reply());
    app.spawn_run("go".into());
    let mut raised = false;
    for _ in 0..200 {
        app.poll_agent();
        if app.approval().is_some() {
            raised = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(raised, "Manual should raise an approval popup");

    let call_id = app.approval().unwrap().call_id.clone();
    app.resolve_current_approval(ApprovalDecision {
        call_id,
        approved: false,
        updated_input: None,
        scope: ApprovalScope::Once,
        auto: false,
    });

    let mut completed = false;
    for _ in 0..200 {
        app.poll_agent();
        if !app.agent_busy() && !app.reverse_request_in_flight() {
            completed = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(completed, "resume should complete after reject");
    assert!(!boom.ran(), "the tool MUST NOT run after a human reject");
    let rejected = app.sessions.current.transcript.iter().any(|l| match l {
        TranscriptLine::Tool { body, .. } => body.contains("rejected by user"),
        _ => false,
    });
    assert!(
        rejected,
        "the rejected-by-user error must feed back as the tool result"
    );
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::Agent(s) if s == "done"
    )));
}

#[test]
fn test_handle_final_output_refreshes() {
    let mut app = composition::app();
    // The driver ships each durable frame; App owns the history. Push the
    // frames before Done so the rebuild on Done reads them.
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        user_msg("hi").into(),
    )));
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("hello back").into(),
    )));
    let msg = SessionMessage::Response {
        request: RequestId(1),
        response: ServerResponse::Done {
            result: Ok(RunResult {
                outcome: RunOutcome::FinalOutput {
                    content: vec![ContentBlock::Text {
                        text: "hello back".into(),
                    }],
                },
                turns: 1,
                usage: Usage {
                    total_tokens: 42,
                    ..Usage::default()
                },
                stop_reason: StopReason::EndTurn,
            }),
        },
    };
    app.start_run_for_test(1);
    app.handle_agent_message(msg);
    assert!(!app.agent_busy());
    assert_eq!(app.sessions.current.run_metrics.cumulative_tokens, 42);
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::User(s) if s == "hi"
    )));
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::Agent(s) if s == "hello back"
    )));
}

#[test]
fn test_permission_ask_raises_popup() {
    let mut app = composition::app();
    let ask = ApprovalRequest {
        call_id: "c1".into(),
        tool_name: "bash".into(),
        input: serde_json::json!({"command": "ls"}),
        options: Vec::new(),
        reason: None,
        delegation: None,
    };
    app.handle_agent_message(SessionMessage::Request {
        request: RequestId(1),
        payload: ServerRequest::Permission { ask: Box::new(ask) },
    });
    assert!(app.approval().is_some());
    assert_eq!(
        app.sessions
            .current
            .prompt
            .as_ref()
            .map(|p| p.request_count())
            .unwrap_or(0),
        1
    );
    let a = app.approval().unwrap();
    assert_eq!(a.tool, "bash");
    assert_eq!(a.call_id, "c1");
}

/// An entitlement ask (deny-log discovery) populates the card with the
/// discovery reason and the two-option layout, not the generic
/// "agent wants to run this tool" prompt.
#[test]
fn test_entitlement_ask_two_option() {
    let mut app = composition::app();
    let ask = ApprovalRequest {
        call_id: "entitlement-ego-browser".into(),
        tool_name: ENTITLEMENT_TOOL.into(),
        input: serde_json::json!({
            "skill": "ego-browser",
            "origin": "user",
            "services": ["com.citrolabs.ego.lite.ego-browser"],
        }),
        options: Vec::new(),
        reason: None,
        delegation: None,
    };
    app.handle_agent_message(SessionMessage::Request {
        request: RequestId(3),
        payload: ServerRequest::Permission { ask: Box::new(ask) },
    });
    let a = app.approval().expect("approval raised");
    assert_eq!(a.tool, ENTITLEMENT_TOOL);
    assert!(
        a.reason.contains("denied during the last command"),
        "entitlement reason must name the discovery, got: {}",
        a.reason
    );
    assert_eq!(a.visible_option_count(), 2);
    assert!(a.two_option_card());
    assert!(!a.remember_hidden());
}

/// A permission ask routed up from a spawned child carries its delegation
/// origin onto the approval card so the user can tell a child's ask from the
/// parent's own tool call. Pins the wire→TUI source-label path: the
/// ApprovalRequest.delegation field lands in Approval.delegation and the
/// card header prefixes the child agent type.
#[test]
fn test_approval_ask_carries_delegation() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let ask = ApprovalRequest {
        call_id: "c1".into(),
        tool_name: "bash".into(),
        input: serde_json::json!({"command": "ls"}),
        options: Vec::new(),
        reason: None,
        delegation: Some(DelegationSource {
            child_id: "child-1".into(),
            subagent_type: "explore".into(),
        }),
    };
    app.handle_agent_message(SessionMessage::Request {
        request: RequestId(2),
        payload: ServerRequest::Permission { ask: Box::new(ask) },
    });
    let a = app.approval().expect("approval raised");
    let d = a.delegation.as_ref().expect("delegation carried");
    assert_eq!(d.child_id, "child-1");
    assert_eq!(d.subagent_type, "explore");
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("explore"),
        "card header prefixes the child agent type: {out}"
    );
}

#[test]
fn test_handle_error_records_system() {
    let mut app = composition::app();
    let msg = SessionMessage::Response {
        request: RequestId(2),
        response: ServerResponse::Done {
            result: Err(RunError {
                category: "provider_exhausted".to_string(),
                message: "provider exhausted: rate limited".to_string(),
            }),
        },
    };
    app.start_run_for_test(2);
    app.handle_agent_message(msg);
    assert!(!app.agent_busy());
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::System(s) if s.contains("agent error")
    )));
}

#[test]
fn test_spawn_run_final_output() {
    let p = Arc::new(FakeProvider::text("real reply"));
    let mut app = app_with_provider(p, ToolRegistry::new());
    app.spawn_run("hi".into());
    // Poll until the spawned task ships its Done message (streaming sends a
    // burst of Deltas first, then Done). Multi-thread runtime runs the task
    // on a worker; poll_agent drains the channel each tick.
    let mut got = false;
    for _ in 0..200 {
        app.poll_agent();
        if !app.agent_busy() {
            got = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(got, "agent message should arrive");
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::Agent(s) if s.contains("real reply")
    )));
    assert!(!app.agent_busy());
}

#[test]
fn test_spawn_run_interruption() {
    let resp = CompletionResponse {
        output: vec![
            OutputItem::Text {
                text: "running".into(),
            },
            OutputItem::ToolCall {
                id: "c1".into(),
                name: "guarded".into(),
                input: serde_json::json!({}),
            },
        ],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    let p = Arc::new(FakeProvider::new(vec![resp]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Guarded));
    let mut app = app_with_provider(p, tools);
    app.spawn_run("do it".into());
    let mut got = false;
    for _ in 0..200 {
        app.poll_agent();
        if app.approval().is_some() {
            got = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(got, "agent message should arrive");
    assert!(app.approval().is_some(), "popup raised");
    assert_eq!(
        app.sessions
            .current
            .prompt
            .as_ref()
            .map(|p| p.request_count())
            .unwrap_or(0),
        1
    );
}

/// Esc-abort before any real content rewinds the frame log past the user
/// echo and any partial turn content, so the transcript drops the user line
/// (the submit is undone) and the input can be restored for editing. Pins
/// the rewind half of the auto-restore-on-interrupt path.
#[test]
fn test_rewind_drops_user_echo() {
    let mut app = composition::app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("hello".into()));
    app.sessions
        .current
        .transcript
        .push_frame(user_msg("hello"));
    app.sessions
        .current
        .transcript
        .push_frame(agent_msg("partial"));
    app.rewind_to_last_user_input();
    assert!(
        app.sessions.current.transcript.frames().is_empty(),
        "user echo + partial turn content dropped from frames"
    );
    assert!(
        !app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::User(s) if s == "hello")),
        "user echo dropped from transcript: {:?}",
        app.sessions.current.transcript
    );
}

#[test]
fn test_resume_after_approval() {
    // Turn 1: model calls guarded tool -> Interruption. Turn 2: final text.
    let responses = vec![
        CompletionResponse {
            output: vec![OutputItem::ToolCall {
                id: "c1".into(),
                name: "guarded".into(),
                input: serde_json::json!({}),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        },
        CompletionResponse {
            output: vec![OutputItem::Text {
                text: "all done".into(),
            }],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        },
    ];
    let p = Arc::new(FakeProvider::new(responses));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(Guarded));
    let mut app = app_with_provider(p, tools);
    app.spawn_run("go".into());
    let mut got = false;
    for _ in 0..200 {
        app.poll_agent();
        if app.approval().is_some() {
            got = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(got && app.approval().is_some());
    // Approve the current approval (one decision for its call_id) and resume.
    let call_id = app.approval().unwrap().call_id.clone();
    app.resolve_current_approval(ApprovalDecision {
        call_id,
        approved: true,
        updated_input: None,
        scope: ApprovalScope::Once,
        auto: false,
    });
    let mut got2 = false;
    for _ in 0..200 {
        app.poll_agent();
        if !app.agent_busy() {
            got2 = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(got2, "resume message should arrive");
    assert!(app.approval().is_none());
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::Agent(s) if s == "all done"
    )));
}

/// resolve_current_approval clears thinking_started_at (and live_block) so
/// the spinner does not read Thinking for up to 2s after a fast approval.
#[test]
fn test_resolve_clears_thinking_window() {
    let mut app = composition::app();
    connect_session(&mut app);
    app.start_run_for_test(1);
    app.sessions.current.prompt = Some(PendingPrompt::permission(RequestId(1), Vec::new()));
    {
        let p = app.run_progress_mut().expect("active run");
        p.thinking_started_at = Some(Instant::now());
        p.live_block = LiveBlock::Thinking;
    }
    app.resolve_current_approval(ApprovalDecision {
        call_id: "c1".into(),
        approved: true,
        updated_input: None,
        scope: ApprovalScope::Once,
        auto: false,
    });
    let p = app.run_progress().expect("active run");
    assert_eq!(p.live_block, LiveBlock::None);
    assert!(
        p.thinking_started_at.is_none(),
        "thinking window must clear on resolve"
    );
}

/// Slash queries (context / status / model) only ship with a live connection.
#[test]
fn test_slash_queries_ship_connected() {
    let provider = Arc::new(FakeProvider::new(vec![]));
    let mut app = app_with_provider(provider, ToolRegistry::new());

    app.run_command(SlashCommand::Context);
    // /context sends a ContextQuery; drain the reply (the session measured as
    // the store holds it) + assert the grid lands.
    for _ in 0..200 {
        app.poll_agent();
        if app
            .sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::ContextGrid(_)))
        {
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(
        app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::ContextGrid(_))),
        "/context should land the breakdown grid"
    );

    app.run_command(SlashCommand::Status);
    assert!(
        app.sessions
            .current
            .capabilities
            .status
            .pending_status_command,
        "Status sets the pending-command flag"
    );
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Status,
        "Status opens the Status pane (not a transcript dump)"
    );

    app.run_command(SlashCommand::Model);
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Model,
        "Model opens the Model pane"
    );

    // /trajectory opens a pane directly from the session log or the empty
    // state, with no server query, so it does not produce a "fetching" system
    // line. The pane is the surface.
    app.run_command(SlashCommand::Trajectory);
    assert_eq!(app.ui.navigation.pane, Pane::Trajectory);

    app.run_command(SlashCommand::Tools);
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Tools,
        "Tools opens the Tools pane"
    );
    assert_eq!(Pane::Tools.label(), "tools");

    app.run_command(SlashCommand::Agents);
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Agents,
        "Agents opens the Agents pane"
    );
    app.tab_cycle_mode();
}

/// The /worktrees pane label is the plural form (the command is /worktrees,
/// the pane lists multiple worktrees). Pinning it catches a regression to
/// the singular "worktree" that would make the label mismatch the command.
#[test]
fn test_worktree_pane_label_plural() {
    assert_eq!(Pane::Worktree.label(), "worktrees");
}

/// A minimal tool so /tools has a positive-signal response (a non-empty
/// snapshot) — an empty registry would reply with an empty list, which cannot
/// be told apart from "no reply" by length alone.
struct MarkerTool;
impl Tool for MarkerTool {
    fn name(&self) -> &str {
        "marker"
    }
    fn description(&self) -> &str {
        "a registered tool"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        input: serde_json::Value,
    ) -> houyicoder_async::PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async move { Ok(input) })
    }
}

/// /agents and /tools ship a wire query and land the server's reply on the
/// agent-type entries and the tool cache, proving the in-proc
/// server round-trip completes for these pane-query commands — not just the
/// pane open. /agents goes None→Some; /tools (with a registered tool) goes
/// empty→non-empty. A break in the driver→server→dispatch chain fails here.
#[test]
fn test_agents_tools_round_trip() {
    let provider = Arc::new(FakeProvider::new(vec![]));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(MarkerTool));
    let mut app = app_with_provider(provider, tools);

    app.run_command(SlashCommand::Agents);
    assert_eq!(app.ui.navigation.pane, Pane::Agents);
    let mut landed = false;
    for _ in 0..300 {
        app.poll_agent();
        if app
            .sessions
            .current
            .capabilities
            .agent_types
            .entries
            .is_some()
        {
            landed = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(
        landed,
        "/agents query must round-trip: the agent types should land"
    );

    app.run_command(SlashCommand::Tools);
    assert_eq!(app.ui.navigation.pane, Pane::Tools);
    let mut landed = false;
    for _ in 0..300 {
        app.poll_agent();
        if app
            .sessions
            .current
            .capabilities
            .tools
            .entries
            .iter()
            .any(|t| t.name == "marker")
        {
            landed = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(
        landed,
        "/tools query must round-trip: the registered tool should appear"
    );
}

/// /memory pane d-action + /memory forget command both ship a MemoryForgetQuery
/// when a session is connected (the carrier-present branch). The pane action routes
/// the row's scope; the command form routes "auto". Pins the send sites so a
/// refactor that drops the scope field or reverts to the no-carrier branch
/// fails here. The observable is the registered pending action — the submit
/// itself writes no transcript line; the outcome lands with the reply. A
/// repeat submit of a key already in flight ships nothing.
#[test]
fn test_forget_ships_queries_connected() {
    let provider = Arc::new(FakeProvider::new(vec![]));
    let mut app = app_with_provider(provider, ToolRegistry::new());
    app.run_command(SlashCommand::Memory);
    // Seed a project-scope row so the cursor lands on a Some(row) + the
    // scope extraction runs (the no-carrier tests hit the None branch).
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(1),
        response: ServerResponse::MemoryList {
            entries: vec![MemorySummaryEntry {
                key: "proj-gate".into(),
                description: "a project rule".into(),
                source: "project".into(),
                scope: "project".into(),
                mtime_secs: 0,
                archived: false,
            }],
        },
    });
    app.forget_memory_at_cursor();
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_forget_keys(),
        vec!["proj-gate".to_string()],
        "pane d-action ships the forget query"
    );
    app.forget_memory_at_cursor();
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_forget_keys(),
        vec!["proj-gate".to_string()],
        "a repeat d-press on the same row ships nothing new"
    );
    assert!(
        !app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("forgetting"))),
        "no dangling in-progress line while the forget is in flight"
    );
    // Command form: /memory forget <key> ships with scope "auto" (the
    // command form has no row to read a scope from).
    app.run_tui_local_command("memory forget build-gate");
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_forget_keys(),
        vec!["build-gate".to_string(), "proj-gate".to_string()],
        "command form ships the forget query"
    );
    app.run_tui_local_command("memory forget build-gate");
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_forget_keys(),
        vec!["build-gate".to_string(), "proj-gate".to_string()],
        "a repeat command forget of the same key ships nothing new"
    );
}

/// The repeat-press guard is enforced at the command layer: while one
/// switch is flipping, a second toggle of the same switch registers nothing
/// new, and the other switch still ships. The state-level guard has its own
/// test; this pins the send-site observable.
#[test]
fn test_toggle_repeat_press_dropped() {
    let provider = Arc::new(FakeProvider::new(vec![]));
    let mut app = app_with_provider(provider, ToolRegistry::new());
    app.run_command(SlashCommand::Memory);
    app.run_tui_local_command("memory toggle auto");
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .toggle_pending(MemoryToggleWhich::Auto),
        "first press registers the flip"
    );
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_toggle_count(),
        1
    );
    app.run_tui_local_command("memory toggle auto");
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_toggle_count(),
        1,
        "a repeat press on the flipping switch ships nothing"
    );
    app.run_tui_local_command("memory toggle dream");
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_toggle_count(),
        2,
        "the other switch stays operable mid-flip"
    );
}

/// /permission git on a connected app takes the server-present branch (mint +
/// ship the query), which the server-less tests skip.
#[test]
fn test_git_ops_ships_connected() {
    let provider = Arc::new(FakeProvider::new(vec![]));
    let mut app = app_with_provider(provider, ToolRegistry::new());
    app.ui.input.editor.set("/permissions git".to_string());
    app.submit_input();
    assert!(app.sessions.current.transcript.iter().any(|l| matches!(
        l,
        TranscriptLine::System(s) if s.contains("ask before git operations")
    )));
}

/// The idle poll seeds mode_cache on the first tick (mode_cache starts None)
/// so the status-bar label renders from session start. Exercises the idle
/// branch + the request_permission_mode send without asserting on the wire.
#[test]
fn test_idle_seeds_mode_query() {
    let provider = Arc::new(FakeProvider::new(vec![]));
    let mut app = app_with_provider(provider, ToolRegistry::new());
    // Fresh app: idle, no approval, no prior status poll -> the idle branch
    // fires request_status + request_permission_mode (mode_cache is None).
    app.poll_agent();
    // The queries ship to the driver; nothing to assert on the wire, but the
    // idle-poll branch executed without panic and minted request ids.
}

/// The /model pane Enter ships a ModelSwitch { model, effort, effort_toggled,
/// speed } over the wire when a session is connected (the carrier-present branch).
/// Pumps the driver + the in-proc server round-trip until the pane stops
/// holding the commit, which either answer to the switch does, then reads the
/// applied model, the receipt, and the absence of a rejection row.
/// Pins the TUI-side wire plumbing: the outbound ModelSwitch->ModelSet mapping
/// and the inbound ModelResult->SessionMessage mapping, which the --lib lcov
/// gate sees (the integration model_wire test covers the server side only).
#[test]
fn test_model_switch_applies() {
    let provider = Arc::new(FakeProvider::new(vec![]));
    let mut app = app_with_provider(provider, ToolRegistry::new());
    app.open_model_pane();
    assert_eq!(app.ui.navigation.pane, Pane::Model, "/model opens the pane");
    // Pump until the host's ModelInfo reply lands: the commit picks from the
    // reply's rows, and an empty pane has nothing to save.
    let mut seeded = false;
    for _ in 0..200 {
        app.poll_agent();
        if !app
            .sessions
            .current
            .capabilities
            .model
            .catalog
            .entries
            .is_empty()
        {
            seeded = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(seeded, "the ModelInfo reply must land before a commit");
    app.commit_model_pick();
    assert!(
        app.sessions.current.capabilities.model.is_pending(),
        "the commit waits for the host's answer before claiming anything"
    );
    // Pump the driver round-trip: the ModelSwitch ships as a ModelSet, the
    // host applies it + replies ModelApplyResult, and the driver forwards the
    // ModelResult. Either answer settles the commit, so the wait ends when the
    // pane stops holding it, and the assertions below say which one arrived.
    let mut reached = false;
    for _ in 0..200 {
        app.poll_agent();
        if !app.sessions.current.capabilities.model.is_pending() {
            reached = true;
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(reached, "the ModelSwitch round trip must answer");
    // A rejected switch writes its reason as a pane outcome line; an applied
    // one writes the receipt below. The two are the reachable answers here.
    let failure_row = |app: &App| {
        app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::System(s) if s.starts_with("model: ")))
    };
    assert!(
        !failure_row(&app),
        "ModelSwitch wire round-trip must not error: {:?}",
        app.sessions.current.transcript
    );
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Transcript,
        "the reply closes the pane"
    );
    // The receipt is formatted from the reply, so it names the model the
    // session will actually send: the snapshot's focused row, which the
    // host resolved and applied.
    let applied_id = app
        .sessions
        .current
        .capabilities
        .model
        .catalog
        .applied
        .id
        .clone();
    assert!(
        app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::System(s)
            if s.starts_with(&format!("Model set to {applied_id} ({applied_id})")))),
        "receipt names the resolved id: {:?}",
        app.sessions.current.transcript
    );
    assert!(
        !app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::System(s)
            if s.trim() == "model: Default")),
        "no bare model: Default line: {:?}",
        app.sessions.current.transcript
    );
}

/// The startup handshake drains a queued trust ask before the run loop,
/// so the trust card is raised without flashing the login screen.
#[test]
fn test_startup_handshake_drains_trust() {
    let p = Arc::new(FakeProvider::text("ok"));
    let (mut app, tx) = app_with_provider_and_tx(p, ToolRegistry::new());
    // Queue a trust ask before the handshake, simulating a server that
    // surfaces the gate before the first draw.
    tx.send(SessionMessage::Request {
        request: RequestId(7),
        payload: ServerRequest::Trust {
            prompt: TrustPrompt {
                project_path: "/proj".into(),
                risks: Vec::new(),
            },
        },
    })
    .unwrap();
    app.startup_handshake(Duration::from_secs(2));
    assert!(
        app.pending_trust().is_some(),
        "handshake drains the trust ask"
    );
    assert_eq!(
        app.sessions.current.prompt.as_ref().map(|p| p.req_id()),
        Some(RequestId(7))
    );
}

/// The startup handshake is harmless when no message arrives within the
/// bounded wait: the app simply proceeds to the run loop with no card.
#[test]
fn test_startup_handshake_empty_timeout() {
    let p = Arc::new(FakeProvider::text("ok"));
    let mut app = app_with_provider(p, ToolRegistry::new());
    app.startup_handshake(Duration::from_millis(50));
    assert!(app.pending_trust().is_none(), "no card on empty handshake");
}

/// A run of frames queued ahead of the trust ask is applied whole, and the
/// ask still raises: the message that ends the wait must not swallow the
/// history queued ahead of it.
#[test]
fn test_startup_handshake_applies_frames() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    for text in ["first", "second", "third"] {
        tx.send(SessionMessage::Event(ServerEvent::Frame(
            user_msg(text).into(),
        )))
        .expect("the connection receiver is alive");
    }
    tx.send(SessionMessage::Request {
        request: RequestId(7),
        payload: ServerRequest::Trust {
            prompt: TrustPrompt {
                project_path: "/proj".into(),
                risks: Vec::new(),
            },
        },
    })
    .expect("the connection receiver is alive");
    app.startup_handshake(Duration::from_secs(2));
    assert!(
        app.pending_trust().is_some(),
        "the ask queued after the frame run still raises"
    );
    let texts: Vec<&str> = app
        .sessions
        .current
        .transcript
        .iter()
        .filter_map(|line| match line {
            TranscriptLine::User(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        texts,
        vec!["first", "second", "third"],
        "the frame run lands whole and in order"
    );
}

/// A batch hands a run back as soon as the frames it holds reach the bound, and
/// the run it handed back leaves the count at zero, so the frames that follow
/// it are measured on their own rather than added to a run already applied.
fn todo_call_frame(id: &str, items: &[(&str, &str)]) -> TranscriptFrame {
    let todos: Vec<serde_json::Value> = items
        .iter()
        .map(|(content, status)| serde_json::json!({"content": content, "status": status}))
        .collect();
    let mut call = ToolCall::new(id, "todo_write");
    call.raw_input = Some(serde_json::json!({"todos": todos}));
    TranscriptFrame::Session(SessionUpdate::ToolCall(call))
}

fn todo_result_frame(id: &str, items: &[(&str, &str)], all_done: bool) -> TranscriptFrame {
    let entries: Vec<serde_json::Value> = items
        .iter()
        .enumerate()
        .map(
            |(i, (c, s))| serde_json::json!({"id": (i + 1).to_string(), "content": c, "status": s}),
        )
        .collect();
    let output = serde_json::json!({
        "todos": if all_done { Vec::new() } else { entries.clone() },
        "old_todos": [],
        "checklist": entries,
        "cleared": all_done,
    });
    TranscriptFrame::Session(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .raw_output(output),
    )))
}

/// A replay split across startup batches stays cold across the split and ends
/// live: the later all-completed batch clears the partial list, and a live
/// result after the drain records its completion timestamp.
#[test]
fn test_startup_replay_flag() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    let open_call: SequencedFrame =
        todo_call_frame("c1", &[("one", "in_progress"), ("two", "pending")]).into();
    let open_result: SequencedFrame =
        todo_result_frame("c1", &[("one", "in_progress"), ("two", "pending")], false).into();
    let bound = open_call.estimated_bytes() + open_result.estimated_bytes();
    tx.send(SessionMessage::Event(ServerEvent::Frame(open_call)))
        .expect("connection alive");
    tx.send(SessionMessage::Event(ServerEvent::Frame(open_result)))
        .expect("connection alive");
    tx.send(SessionMessage::Event(ServerEvent::Frame(
        user_msg("split").into(),
    )))
    .expect("connection alive");
    tx.send(SessionMessage::Event(ServerEvent::Frame(
        todo_call_frame("c2", &[("one", "completed"), ("two", "completed")]).into(),
    )))
    .expect("connection alive");
    tx.send(SessionMessage::Event(ServerEvent::Frame(
        todo_result_frame("c2", &[("one", "completed"), ("two", "completed")], true).into(),
    )))
    .expect("connection alive");
    tx.send(SessionMessage::Response {
        request: RequestId(7),
        response: ServerResponse::Status {
            snapshot: Box::new(StatusSnapshot::default()),
        },
    })
    .expect("connection alive");
    app.drain_startup(Duration::from_secs(2), bound);
    assert!(
        app.sessions.current.todos.items.is_empty(),
        "the replayed all-completed result cleared the partial list"
    );
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        todo_call_frame("c3", &[("one", "completed"), ("two", "completed")]).into(),
    )));
    let live = todo_result_frame("c3", &[("one", "completed"), ("two", "completed")], true);
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(live.into())));
    assert!(
        app.sessions.current.todos.completion_at.contains_key("two"),
        "the replay flag is off after the status reply"
    );
}

/// Trust gate before replay: the flag stays set after the drain breaks on the
/// trust card, so history arriving after consent still clears cold.
#[test]
fn test_startup_trust_replay() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    tx.send(SessionMessage::Request {
        request: RequestId(7),
        payload: ServerRequest::Trust {
            prompt: TrustPrompt {
                project_path: "/proj".into(),
                risks: Vec::new(),
            },
        },
    })
    .expect("connection alive");
    app.drain_startup(Duration::from_secs(2), usize::MAX);
    assert!(app.pending_trust().is_some());
    for frame in [
        todo_call_frame("c1", &[("done", "completed")]),
        todo_result_frame("c1", &[("done", "completed")], true),
    ] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert!(
        app.sessions.current.todos.items.is_empty(),
        "history after trust stays cold"
    );
    assert!(app.sessions.current.todos.completion_at.is_empty());
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(8),
        response: ServerResponse::Status {
            snapshot: Box::new(StatusSnapshot::default()),
        },
    });
    for frame in [
        todo_call_frame("c2", &[("done", "completed")]),
        todo_result_frame("c2", &[("done", "completed")], true),
    ] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert!(
        app.sessions
            .current
            .todos
            .completion_at
            .contains_key("done")
    );
}

/// Drain timeout before replay: delayed history frames still read cold until
/// the status boundary arrives.
#[test]
fn test_startup_timeout_replay() {
    let (_tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    app.drain_startup(Duration::from_millis(10), usize::MAX);
    for frame in [
        todo_call_frame("c1", &[("done", "completed")]),
        todo_result_frame("c1", &[("done", "completed")], true),
    ] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert!(app.sessions.current.todos.items.is_empty());
    assert!(app.sessions.current.todos.completion_at.is_empty());
}

#[test]
fn test_startup_batch_hands_back() {
    let frames: Vec<SequencedFrame> = ["first", "second", "third"]
        .into_iter()
        .map(|text| user_msg(text).into())
        .collect();
    let two_frames = frames[0].estimated_bytes() + frames[1].estimated_bytes();
    let mut batch = StartupBatch::new(two_frames);
    assert!(
        batch.push(frames[0].clone()).is_none(),
        "a run below the bound stays held"
    );
    let applied = batch
        .push(frames[1].clone())
        .expect("the run reaches the bound");
    assert_eq!(applied.len(), 2, "the run the bound released");
    assert!(
        batch.push(frames[2].clone()).is_none(),
        "the applied run left the count at zero"
    );
    assert_eq!(
        batch.take().len(),
        1,
        "the drain takes the frames it still holds"
    );
}

/// Drain a startup run of user frames at the given batch bound, reporting the
/// rows the run completed on, how many times the transcript was re-derived while
/// they arrived, and whether a trust ask queued behind them still raised.
fn drain_at_bound(texts: &[&str], bound: usize) -> (Vec<String>, u64, bool) {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    for text in texts {
        tx.send(SessionMessage::Event(ServerEvent::Frame(
            user_msg(text).into(),
        )))
        .expect("the connection receiver is alive");
    }
    tx.send(SessionMessage::Request {
        request: RequestId(7),
        payload: ServerRequest::Trust {
            prompt: TrustPrompt {
                project_path: "/proj".into(),
                risks: Vec::new(),
            },
        },
    })
    .expect("the connection receiver is alive");
    let derived_before = app.sessions.current.transcript.revision();
    app.drain_startup(Duration::from_secs(2), bound);
    let rows: Vec<String> = app
        .sessions
        .current
        .transcript
        .iter()
        .filter_map(|line| match line {
            TranscriptLine::User(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    let derived = app.sessions.current.transcript.revision() - derived_before;
    (rows, derived, app.pending_trust().is_some())
}

/// The same history at two bounds settles on the same rows in the same order,
/// and the ask queued behind it raises either way.
///
/// The bound decides when a run is applied, not what it contains, so the rows
/// of the split leg must equal the rows of the run applied whole. The
/// re-derivation count is what keeps that agreement from being read off a test
/// that would pass just as well if the bound were ignored: the split leg
/// re-derives once per run it releases, which is more than the one run the
/// whole leg applies. The ask is behind the frames in both legs, so the count
/// the ask costs is the same on each side of the comparison.
#[test]
fn test_startup_batches_settle_alike() {
    let texts = ["first", "second", "third"];
    let (whole_rows, whole_derived, whole_ask) = drain_at_bound(&texts, usize::MAX);
    let (split_rows, split_derived, split_ask) = drain_at_bound(&texts, 1);
    assert!(whole_ask && split_ask, "the ask behind the frames raises");
    assert_eq!(
        split_rows, whole_rows,
        "a run applied at the bound holds what the run applied whole holds"
    );
    assert!(
        split_derived >= whole_derived + texts.len() as u64 - 1,
        "the bound releases the run as it arrives: {whole_derived} re-derivations whole against \
         {split_derived} split"
    );
}

fn thought_msg(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

fn acpx_frame(method: AcpxMethod, params: serde_json::Value) -> TranscriptFrame {
    TranscriptFrame::Acpx(AcpxNotification::new(method, params))
}

/// A poll batch that ends at the cap between a queued message and the
/// delivery mark the host sends beside it, while the run is still
/// active. A rebuild that saw the message without the mark would read it as
/// opening a turn of its own and close the running turn early, rendering a
/// premature summary for a turn that is still running. The poll extends past
/// the cap while the batch ends on a user message, so one batch applies the
/// completed order and the running turn stays open until its record arrives.
/// The run must be active for the test to judge anything: an idle fold
/// closes the log's trailing turn at the window end by design, which derives
/// a row from the open turn whether or not the mark made the batch. The
/// session carries no driver: the test's own sender is the only frame source,
/// so the batch ends exactly where the test queued it.
#[test]
fn test_batch_keeps_mark() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    app.sessions.current.run.start(RequestId(0), Instant::now());
    let send = |frame: TranscriptFrame| {
        tx.send(SessionMessage::Event(ServerEvent::Frame(frame.into())))
            .expect("the connection receiver is alive")
    };
    send(user_msg("start"));
    for i in 0..MAX_AGENT_MESSAGES_PER_POLL - 2 {
        send(thought_msg(&format!("step {i}")));
    }
    send(user_msg("interject"));
    send(acpx_frame(
        AcpxMethod::ContextMidTurnInput,
        serde_json::json!({}),
    ));
    let rows = |app: &App| {
        app.sessions
            .current
            .transcript
            .iter()
            .filter(|l| matches!(l, TranscriptLine::ThoughtFor { .. }))
            .count()
    };
    app.poll_agent();
    assert_eq!(
        rows(&app),
        0,
        "the marked message joins the running turn, so no row derives yet"
    );
    send(acpx_frame(
        AcpxMethod::ContextRunCompleted,
        serde_json::json!({ "ms": 5_000 }),
    ));
    app.poll_agent();
    assert_eq!(rows(&app), 1, "the record closes the turn exactly once");
}

/// Frames that arrive in one poll batch each keep the identity they carried
/// into the resident log: batching groups the rebuild, but it must not blur
/// the per-frame stream metadata.
#[test]
fn test_batch_keeps_identity() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    let send = |seq: u64, id: &str, text: &str| {
        tx.send(SessionMessage::Event(ServerEvent::Frame(SequencedFrame {
            seq: Some(EventSeq(seq)),
            event_id: Some(DurableEventId(id.to_string())),
            frame: user_msg(text),
        })))
        .expect("the connection receiver is alive")
    };
    send(1, "01ARZ3NDEKTSV4RRFFQ69G5FAV", "first");
    send(2, "01ARZ3NDEKTSV4RRFFQ69G5FBW", "second");
    app.poll_agent();
    let ids: Vec<Option<&str>> = app
        .sessions
        .current
        .transcript
        .frames()
        .iter()
        .map(|sf| sf.event_id.as_ref().map(|id| id.0.as_str()))
        .collect();
    assert_eq!(
        ids,
        vec![
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            Some("01ARZ3NDEKTSV4RRFFQ69G5FBW")
        ],
        "each frame keeps its own identity through the batch"
    );
}

mod send_failure;
mod shell;

mod approval_render;
mod coalesce;
mod compact;
mod interrupted_turn;
mod lifecycle;
mod stream;
