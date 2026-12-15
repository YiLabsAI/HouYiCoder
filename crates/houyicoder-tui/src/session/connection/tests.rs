use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use houyicoder_async::PFut;
use houyicoder_client::{Client, Transport};
use houyicoder_protocol::envelope::{
    ClientFrame, DurableEventId, EventEnvelope, EventSeq, RequestId, ResponseEnvelope,
    ResponsePayload, ServerFrame, ServerRequestEnvelope, ServerRequestPayload,
};
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::framing;
use houyicoder_protocol::frontend::FrontendRequest;
use houyicoder_protocol::frontend::event::FrontendEvent;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};
use houyicoder_protocol::handshake::Hello;

use super::*;
use crate::agent_message::{ConnectionEvent, ServerEvent, ServerRequest, ServerResponse};
use crate::composition::shared_runtime;
use crate::test_harness::agent_entry;
use crate::test_harness::live_session;
use crate::transcript::SequencedFrame;
use houyicoder_protocol::acpx::{AcpxMethod, AcpxNotification};
use houyicoder_protocol::frontend::PendingInputId;
use houyicoder_protocol::frontend::QueuedInput;
use houyicoder_protocol::frontend::SessionId;
use houyicoder_protocol::frontend::compact::CompactReply;
use houyicoder_protocol::frontend::context::ContextBreakdown;
use houyicoder_protocol::frontend::debug::DebugLevel;
use houyicoder_protocol::frontend::debug::DebugState;
use houyicoder_protocol::frontend::hooks::HookEntry;
use houyicoder_protocol::frontend::memory::{
    MemoryChange, MemoryChangeCausality, MemoryChangeId, MemoryChangeOrigin, MemoryChangeScope,
    MemoryOperation,
};
use houyicoder_protocol::frontend::memory::{MemoryDetail, MemorySummaryEntry, ToggleState};
use houyicoder_protocol::frontend::model::ModelCatalog;
use houyicoder_protocol::frontend::model::{
    AppliedModel, EffectiveFrom, ModelApplyResult, ModelChoice, PersistenceOutcome, SpeedMode,
};
use houyicoder_protocol::frontend::permission::{PermissionMode, PermissionRule};
use houyicoder_protocol::frontend::run::RunError;
use houyicoder_protocol::frontend::skills::SkillEntry;
use houyicoder_protocol::frontend::status::StatusSnapshot;
use houyicoder_protocol::frontend::tools::ToolEntry;
use houyicoder_protocol::frontend::trajectory::TrajectoryResponse;
use houyicoder_protocol::frontend::trust::TrustPrompt;
use std::future::pending;
use std::sync::mpsc::channel;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::timeout;

fn sid() -> SessionId {
    SessionId::new("s1")
}

/// The inject notification's method + params must match exactly what the
/// server's handle_session_notification reads, else mid-turn injection
/// silently no-ops.
#[test]
fn test_inject_shape() {
    let input = QueuedInput::new("also check the logs");
    let n = inject_notification(&sid(), &input);
    assert_eq!(n.method, "session/inject");
    let p = n.params.expect("params present");
    assert_eq!(p.get("input"), Some(&serde_json::json!(input)));
    assert_eq!(p.get("sessionId").and_then(|v| v.as_str()), Some("s1"));
}

/// The queue_remove notification carries the exact queue identity.
#[test]
fn test_remove_shape() {
    let id = PendingInputId(42);
    let n = queue_remove_notification(&sid(), id);
    assert_eq!(n.method, "session/queue_remove");
    let p = n.params.expect("params present");
    assert_eq!(p.get("id"), Some(&serde_json::json!(id)));
}

/// The inject_child notification's method + params must match what the
/// server reads to route a steering text into a child's inbox, else
/// steering silently no-ops.
#[test]
fn test_inject_child_notif_shape() {
    let n = inject_child_notification("c1", "focus on the auth module");
    assert_eq!(n.method, "session/inject_child");
    let p = n.params.expect("params present");
    assert_eq!(p.get("childSid").and_then(|v| v.as_str()), Some("c1"));
    assert_eq!(
        p.get("text").and_then(|v| v.as_str()),
        Some("focus on the auth module")
    );
}

/// The abort-child-turn notification carries the childSid the server's
/// handle_session_notification reads. A typo in the method name or the
/// param key would make the per-turn abort silently no-op.
#[test]
fn test_cancel_child_notif_shape() {
    let n = cancel_child_turn_notification("c1");
    assert_eq!(n.method, "session/cancel_child_turn");
    let p = n.params.expect("params present");
    assert_eq!(p.get("childSid").and_then(|v| v.as_str()), Some("c1"));
}

/// The kill-all notification carries the method name the server's
/// handle_session_notification routes to kill_all_children. A typo would
/// make the fleet kill-all silently no-op.
#[test]
fn test_kill_all_notif_shape() {
    let n = kill_all_notification();
    assert_eq!(n.method, "session/kill_all");
}

/// The kill-child notification carries the method + childSid the server's
/// handle_session_notification routes to kill_child. A typo in either would
/// make a single-kill silently no-op.
#[test]
fn test_kill_child_notif_shape() {
    let n = kill_child_notification("c1");
    assert_eq!(n.method, "session/kill_child");
    let p = n.params.expect("params present");
    assert_eq!(p.get("childSid").and_then(|v| v.as_str()), Some("c1"));
}

/// The hand-over notification carries the method and childSid the server
/// routes to background_child. A typo in either would leave the reader's
/// request silently doing nothing, and the turn it meant to free would stay
/// blocked.
#[test]
fn test_background_child_notif_shape() {
    let n = background_child_notification("c1");
    assert_eq!(n.method, "session/background_child");
    let p = n.params.expect("params present");
    assert_eq!(p.get("childSid").and_then(|v| v.as_str()), Some("c1"));
}

/// The focus report carries the method and the boolean field the server
/// reads. A report under another name, or with the flag under another key,
/// leaves the host treating this terminal as never having reported, which
/// keeps the away timer off and the summary unavailable.
#[test]
fn test_focus_notif_shape() {
    for focused in [true, false] {
        let n = focus_notification(focused);
        assert_eq!(n.method, "session/focus");
        let p = n.params.expect("params present");
        assert_eq!(p.get("focused"), Some(&serde_json::json!(focused)));
    }
}

// --- request-identifier allocation ---

/// A fresh connection issues its first identifier at zero and counts up by
/// one per call.
#[test]
fn test_request_id_starts_zero() {
    let (app, _events) = live_session();
    let session = app
        .sessions
        .current
        .connection
        .as_ref()
        .expect("connected session");
    assert_eq!(session.next_request_id().unwrap(), RequestId(0));
    assert_eq!(session.next_request_id().unwrap(), RequestId(1));
}

/// The u64 boundary refuses allocation rather than wrapping onto zero, and
/// the refusal is stable: the counter stays at the maximum and every later
/// call keeps returning Exhausted.
#[test]
fn test_request_id_exhaustion_stable() {
    let (app, _events) = live_session();
    let session = app
        .sessions
        .current
        .connection
        .as_ref()
        .expect("connected session");
    session.next_req_id.set(u64::MAX - 1);
    assert_eq!(
        session.next_request_id().unwrap(),
        RequestId(u64::MAX - 1),
        "the last identifier is issued at the boundary"
    );
    assert_eq!(session.next_request_id(), Err(RequestIdExhausted));
    assert_eq!(session.next_request_id(), Err(RequestIdExhausted));
    assert_eq!(
        session.next_req_id.get(),
        u64::MAX,
        "the counter never wraps"
    );
    assert!(
        session.take_exhaustion_notice(),
        "the first exhaustion observation announces once"
    );
    assert!(
        !session.take_exhaustion_notice(),
        "later observations stay quiet instead of repeating"
    );
    assert_eq!(
        format!("{}", RequestIdExhausted),
        "request ID sequence exhausted",
        "the error carries a readable message"
    );
}

/// Each connection owns an independent sequence: advancing one leaves a
/// fresh connection still issuing from zero.
#[test]
fn test_request_id_sequence_independent() {
    let (a, _ea) = live_session();
    let (b, _eb) = live_session();
    let first = a
        .sessions
        .current
        .connection
        .as_ref()
        .expect("connected session");
    let second = b
        .sessions
        .current
        .connection
        .as_ref()
        .expect("connected session");
    first.next_req_id.set(7);
    assert_eq!(first.next_request_id().unwrap(), RequestId(7));
    assert_eq!(second.next_request_id().unwrap(), RequestId(0));
}

/// A KillChild command drains through the driver as a session/kill_child
/// notification on the wire. Pins the driver dispatch mapping the pure
/// shape test cannot reach.
#[tokio::test]
async fn test_drive_kill_child_forwards() {
    let run = FakeEngine::new()
        .drive(vec![ClientCommand::KillChild {
            child_sid: "c1".into(),
        }])
        .await;
    assert!(
        run.sent
            .iter()
            .any(|f| f.contains("session/kill_child") && f.contains("c1")),
        "the KillChild command forwarded a session/kill_child notification: {run:?}"
    );
}

/// A BackgroundChild command drains through the driver as a
/// session/background_child notification on the wire. Pins the driver dispatch
/// mapping, which the pure shape test cannot reach.
#[tokio::test]
async fn test_drive_background_child_forwards() {
    let run = FakeEngine::new()
        .drive(vec![ClientCommand::BackgroundChild {
            child_sid: "c1".into(),
        }])
        .await;
    assert!(
        run.sent
            .iter()
            .any(|f| f.contains("session/background_child") && f.contains("c1")),
        "the BackgroundChild command forwarded a hand-over notification: {run:?}"
    );
}

/// A CancelChildTurn command drains through the driver as a
/// session/cancel_child_turn notification on the wire. Pins the driver
/// dispatch for the per-turn interrupt path that Esc fires when viewing a
/// running child. Mirrors the kill-child forwarding test.
#[tokio::test]
async fn test_drive_cancel_child_forwards() {
    let run = FakeEngine::new()
        .drive(vec![ClientCommand::CancelChildTurn {
            child_sid: "c1".into(),
        }])
        .await;
    assert!(
        run.sent
            .iter()
            .any(|f| f.contains("session/cancel_child_turn") && f.contains("c1")),
        "the CancelChildTurn command forwarded a session/cancel_child_turn notification: {run:?}"
    );
}

/// A read failure (the engine closed or the transport broke mid-stream)
/// must surface as ConnectionLost so the App clears agent_busy and sweeps
/// pending pane marks. The prior silent return wedged the TUI on any
/// engine-side fatal.
#[tokio::test]
async fn test_drive_client_read_done() {
    let mut engine = FakeEngine::new();
    engine.close();
    let run = engine.drive(Vec::new()).await;
    match run.msgs.last() {
        Some(SessionMessage::Connection(ConnectionEvent::Lost { cause: message, .. })) => {
            assert!(
                message.contains("connection lost"),
                "expected a connection-lost message, got: {message}"
            );
        }
        other => panic!("expected ConnectionLost on read error, got {other:?}"),
    }
}

/// A RenameSessionQuery forwards with the req_id and both identity fields,
/// so the status command's rename lands on the intended session.
#[tokio::test]
async fn test_drive_forwards_rename_command() {
    let run = FakeEngine::new()
        .drive(vec![ClientCommand::RenameSessionQuery {
            req_id: RequestId(1),
            session_id: SessionId::new("s1"),
            name: "daily-fixes".into(),
        }])
        .await;
    assert!(
        run.has_request(
            1,
            |p| matches!(p, FrontendRequest::RenameSession { session_id, name }
                if session_id.0 == "s1" && name == "daily-fixes")
        ),
        "rename lost its session identity in dispatch: {run:?}"
    );
    assert_eq!(run.requests().len(), 1);
}

/// The focus command leaves as a notification carrying the flag, because
/// the host never answers it. A request frame would make the driver wait for
/// a reply that does not exist, and an unreported flag would keep the host
/// from ever beginning the away timer.
#[tokio::test]
async fn test_drive_forwards_focus() {
    let run = FakeEngine::new()
        .drive(vec![
            ClientCommand::ReportFocus { focused: false },
            ClientCommand::ReportFocus { focused: true },
        ])
        .await;
    let reported: Vec<bool> = run
        .sent
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim_end()).ok())
        .filter(|frame| frame.get("method").and_then(|m| m.as_str()) == Some("session/focus"))
        .filter_map(|frame| {
            frame
                .get("params")
                .and_then(|p| p.get("focused"))
                .and_then(|v| v.as_bool())
        })
        .collect();
    assert_eq!(
        reported,
        vec![false, true],
        "each focus change must reach the host in order: {run:?}"
    );
    assert!(
        run.notification("session/focus").is_some(),
        "the focus report must keep its method name: {run:?}"
    );
}

/// A ServerFrame::Event carrying AgentStatus is translated to
/// SessionMessage::AgentStatus by the driver, preserving every field.
#[tokio::test]
async fn test_drive_translates_agent_status() {
    let mut engine = FakeEngine::new();
    engine.event(FrontendEvent::AgentStatus {
        agent_id: "c1".into(),
        subagent_type: "explore".into(),
        description: String::new(),
        backend: None,
        foreground: false,
        turn: 2,
        tokens: 150,
        tool_uses: 3,
        last_activity: Some("grep".into()),
        completed: None,
    });
    engine.close();
    let run = engine.drive(Vec::new()).await;
    assert!(
        matches!(
            run.msgs.first(),
            Some(SessionMessage::Connection(ConnectionEvent::Ready))
        ),
        "the handshake success arrives first: {run:?}"
    );
    match run.msgs.get(1) {
        Some(SessionMessage::Event(ServerEvent::AgentStatus {
            agent_id,
            turn,
            tokens,
            ..
        })) => {
            assert_eq!(agent_id, "c1");
            assert_eq!(*turn, 2);
            assert_eq!(*tokens, 150);
        }
        other => panic!("expected AgentStatus, got {other:?}"),
    }
}

/// Frames mapped from durable log entries reach the event loop with the
/// identity their envelopes carried, so the frame log can name each row
/// after the entry that produced it. Both frame branches keep it: the
/// session update and the acpx notification that becomes a transcript
/// frame.
#[tokio::test]
async fn test_drive_keeps_identity() {
    let mut engine = FakeEngine::new();
    engine.durable_event(
        "01ARZ3NDEKTSV4RRFFQ69G5FAV",
        FrontendEvent::SessionUpdate {
            update: SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text {
                text: "hi".into(),
            })),
        },
    );
    engine.durable_event(
        "01ARZ3NDEKTSV4RRFFQ69G5FBW",
        FrontendEvent::Acpx {
            notification: AcpxNotification::new(
                AcpxMethod::ContextSummary,
                serde_json::json!({"text": "earlier turn, condensed"}),
            ),
        },
    );
    engine.close();
    let run = engine.drive(Vec::new()).await;
    let frames: Vec<&SequencedFrame> = run
        .msgs
        .iter()
        .filter_map(|m| match m {
            SessionMessage::Event(ServerEvent::Frame(sequenced)) => Some(sequenced),
            _ => None,
        })
        .collect();
    let ids: Vec<Option<&str>> = frames
        .iter()
        .map(|sf| sf.event_id.as_ref().map(|id| id.0.as_str()))
        .collect();
    let seqs: Vec<Option<EventSeq>> = frames.iter().map(|sf| sf.seq).collect();
    assert_eq!(
        ids,
        [
            Some("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            Some("01ARZ3NDEKTSV4RRFFQ69G5FBW")
        ],
        "each frame keeps the durable identity its envelope carried: {run:?}"
    );
    assert_eq!(
        seqs,
        [Some(EventSeq(1)), Some(EventSeq(2))],
        "each frame keeps the stream position it arrived on: {run:?}"
    );
}

/// An acpx method this build cannot name does not end the session: the read
/// lands on the unrecognized method, the driver drops it, and the events
/// behind it still arrive.
#[tokio::test]
async fn test_drive_survives_unknown_method() {
    let mut engine = FakeEngine::new();
    engine.unknown_acpx_method("acpx/context/future_note");
    engine.event(FrontendEvent::SystemLine {
        text: "after".into(),
    });
    engine.close();
    let run = engine.drive(Vec::new()).await;
    // The unknown notification becomes no frame: a frame nothing can draw
    // would still occupy a slot in the rebuild window.
    assert!(
        !run.msgs
            .iter()
            .any(|m| matches!(m, SessionMessage::Event(ServerEvent::Frame(_)))),
        "no frame for the unknown notification: {run:?}"
    );
    // And the event behind it still arrives: the read did not end on it.
    let lines: Vec<&str> = run
        .msgs
        .iter()
        .filter_map(|m| match m {
            SessionMessage::Event(ServerEvent::SystemLine { text }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        lines,
        ["after"],
        "the event after the unknown one is translated: {run:?}"
    );
}

/// The pending-notification report reaches the event loop as its own event
/// kind: the idle wake reads it, so the translation must not fold it into a
/// frame the transcript would draw.
#[tokio::test]
async fn test_drive_translates_pending_report() {
    let mut engine = FakeEngine::new();
    engine.event(FrontendEvent::NotificationsPending { count: 3 });
    engine.close();
    let run = engine.drive(Vec::new()).await;
    let counts: Vec<u32> = run
        .msgs
        .iter()
        .filter_map(|m| match m {
            SessionMessage::Event(ServerEvent::NotificationsPending { count }) => Some(*count),
            _ => None,
        })
        .collect();
    assert_eq!(
        counts,
        [3],
        "the report arrives as the wake signal: {run:?}"
    );
}

/// The drain command carries its session id and skill set to the wire as the
/// typed request the server dispatches: an idle client's wake is a real
/// request, not a notification the serve loop would drop.
#[tokio::test]
async fn test_drive_sends_drain_request() {
    let engine = FakeEngine::new();
    let run = engine
        .drive(vec![ClientCommand::NotificationDrain {
            req_id: RequestId(9),
            session_id: SessionId("sess-1".to_string()),
            disabled_skills: ["disabled-skill".to_string()].into_iter().collect(),
        }])
        .await;
    assert!(
        run.has_request(9, |p| matches!(
            p,
            FrontendRequest::NotificationDrain {
                session_id,
                disabled_skills
            } if session_id.0 == "sess-1" && disabled_skills.contains("disabled-skill")
        )),
        "the drain command maps to its typed request: {run:?}"
    );
}

// --- driver dispatch and translation contracts ---

/// A fake engine at the other end of the connection. It speaks the full
/// handshake, plays the frames it was loaded with in order (an exhausted
/// load blocks on reads), records every frame the client sent, and can
/// break its write side after a counted send to exercise send-failure
/// deaths.
struct FakeEngine {
    seq: u64,
    next_req: u64,
    sent_count: usize,
    fail_sends_after: Option<usize>,
    load: VecDeque<Result<String, ProtocolError>>,
    sent: Arc<Mutex<Vec<String>>>,
}

impl FakeEngine {
    /// An engine that completes the handshake and then waits.
    fn new() -> Self {
        Self {
            seq: 0,
            next_req: 0,
            sent_count: 0,
            fail_sends_after: None,
            load: VecDeque::from(vec![Ok(line_of(&Hello::local()))]),
            sent: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Break the send side after n successful sends (1 = right after the
    /// handshake).
    fn fail_sends_after(mut self, n: usize) -> Self {
        self.fail_sends_after = Some(n);
        self
    }

    /// Queue an event for the client, issuing the next event seq.
    fn event(&mut self, e: FrontendEvent) {
        self.seq += 1;
        self.load
            .push_back(Ok(line_of(&ServerFrame::Event(EventEnvelope::new(
                EventSeq(self.seq),
                e,
            )))));
    }

    /// Queue an event mapped from a durable log entry: the envelope
    /// carries the entry identity beside the issued seq.
    fn durable_event(&mut self, id: &str, e: FrontendEvent) {
        self.seq += 1;
        let envelope =
            EventEnvelope::durable(EventSeq(self.seq), e, DurableEventId(id.to_string()));
        self.load
            .push_back(Ok(line_of(&ServerFrame::Event(envelope))));
    }

    /// Queue a frame naming an acpx method this build does not model, as a
    /// newer session would send it. Written from a literal because the typed
    /// notification cannot name a method this build does not have.
    fn unknown_acpx_method(&mut self, method: &str) {
        self.seq += 1;
        let frame = serde_json::json!({
            "role": "event",
            "data": {
                "seq": self.seq,
                "payload": {
                    "Acpx": {
                        "notification": { "method": method, "params": { "secs": 12 } }
                    }
                }
            }
        })
        .to_string();
        self.load.push_back(Ok(frame));
    }

    /// Queue a response for the client, issuing the next request id.
    fn response(&mut self, payload: ResponsePayload) {
        self.next_req += 1;
        self.load
            .push_back(Ok(line_of(&ServerFrame::Response(ResponseEnvelope::new(
                RequestId(self.next_req),
                payload,
            )))));
    }

    /// Queue a reverse request the client must answer.
    fn reverse_request(&mut self, req_id: u64, payload: ServerRequestPayload) {
        self.load.push_back(Ok(line_of(&ServerFrame::Request(
            ServerRequestEnvelope::new(RequestId(req_id), payload),
        ))));
    }

    /// Break the read side: the engine ends the connection once its queued
    /// frames are delivered.
    fn close(&mut self) {
        self.load.push_back(Err(ProtocolError::new(
            ErrorCategory::Unavailable,
            "done",
            false,
        )));
    }

    /// Run the connection against this engine with the commands preloaded
    /// and collect what the driver did. When post-handshake frames are queued,
    /// the command channel stays open until the engine closes; otherwise it
    /// closes once the queued commands are pushed so the driver drains them
    /// and exits immediately instead of waiting out the safety timeout.
    async fn drive(self, commands: Vec<ClientCommand>) -> SessionRun {
        let has_post_hello_frames = self.load.len() > 1;
        let client = Client::new(Box::new(self));
        let (cmd_tx, cmd_rx) = unbounded_channel::<ClientCommand>();
        let (agent_tx, agent_rx) = channel::<SessionMessage>();
        for cmd in commands {
            cmd_tx.send(cmd).ok();
        }
        let _keep_alive = has_post_hello_frames.then_some(cmd_tx);
        let _ = timeout(
            Duration::from_millis(500),
            drive_client(client, cmd_rx, AgentSender::new(agent_tx)),
        )
        .await;
        let mut msgs = Vec::new();
        while let Ok(m) = agent_rx.try_recv() {
            msgs.push(m);
        }
        let sent = SENT_LOG.with(|c| c.borrow_mut().take());
        SessionRun {
            msgs,
            sent: sent
                .map(|log| log.lock().unwrap().clone())
                .unwrap_or_default(),
        }
    }
}

thread_local! {
    /// The engine records sends into a thread-local log so the Transport
    /// impl can stay on an owned struct; drive() takes it back out at the
    /// end of the run.
    static SENT_LOG: RefCell<Option<Arc<Mutex<Vec<String>>>>> = const { RefCell::new(None) };
}

impl Transport for FakeEngine {
    fn send_frame(&mut self, frame: &str) -> PFut<'_, Result<(), ProtocolError>> {
        self.sent_count += 1;
        if self.fail_sends_after.is_some_and(|n| self.sent_count > n) {
            return Box::pin(async {
                Err(ProtocolError::new(
                    ErrorCategory::Unavailable,
                    "pipe broken",
                    false,
                ))
            });
        }
        self.sent.lock().unwrap().push(frame.to_string());
        Box::pin(async { Ok(()) })
    }

    fn recv_frame(&mut self) -> PFut<'_, Result<Option<String>, ProtocolError>> {
        match self.load.pop_front() {
            Some(Ok(line)) => Box::pin(async move { Ok(Some(line)) }),
            Some(Err(e)) => Box::pin(async move { Err(e) }),
            None => Box::pin(async {
                pending::<()>().await;
                Ok(None)
            }),
        }
    }
}

impl Drop for FakeEngine {
    fn drop(&mut self) {
        SENT_LOG.with(|c| {
            let mut slot = c.borrow_mut();
            if slot.is_none() {
                *slot = Some(self.sent.clone());
            }
        });
    }
}

/// What one connection against a fake engine produced: every message the
/// driver emitted and every frame it sent.
#[derive(Debug)]
struct SessionRun {
    msgs: Vec<SessionMessage>,
    sent: Vec<String>,
}

impl SessionRun {
    /// Whether a request carrying this req_id and payload shape was sent.
    fn has_request(&self, id: u64, payload: fn(&FrontendRequest) -> bool) -> bool {
        self.requests().iter().any(|f| match f {
            ClientFrame::Request(env) => env.req_id == RequestId(id) && payload(&env.payload),
            _ => false,
        })
    }

    /// The requests the driver sent, decoded to typed envelopes; the
    /// handshake and the notifications are not requests.
    fn requests(&self) -> Vec<ClientFrame> {
        self.sent
            .iter()
            .filter_map(|line| serde_json::from_str::<ClientFrame>(line.trim_end()).ok())
            .filter(|f| matches!(f, ClientFrame::Request(_)))
            .collect()
    }

    /// The body of the notification sent under this method name. A
    /// notification carries no request id, so it cannot be decoded as a
    /// request frame; reading the method back from the raw line is what
    /// shows the server will route it.
    fn notification(&self, method: &str) -> Option<serde_json::Value> {
        self.sent
            .iter()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line.trim_end()).ok())
            .find(|frame| frame.get("method").and_then(|m| m.as_str()) == Some(method))
    }
}

/// Encode one value as a framed line the transport layer can deliver.
fn line_of<T: serde::Serialize>(value: &T) -> String {
    framing::encode(value).expect("encode")
}

/// Each query command the driver forwards must carry the minted req_id and
/// the exact request payload; a mismatched dispatch silently drops the verb
/// and the reply never routes.
#[tokio::test]
async fn test_drive_forwards_query_commands() {
    let run = FakeEngine::new()
        .drive(vec![
            ClientCommand::TrajectoryQuery {
                req_id: RequestId(1),
            },
            ClientCommand::ToolListQuery {
                req_id: RequestId(2),
            },
            ClientCommand::HooksQuery {
                req_id: RequestId(3),
            },
            ClientCommand::MemoryShowQuery {
                req_id: RequestId(4),
                key: "key-a".into(),
            },
            ClientCommand::PermissionAskBeforeGitQuery {
                req_id: RequestId(5),
                enabled: None,
            },
            ClientCommand::PermissionAskBeforeGitQuery {
                req_id: RequestId(6),
                enabled: Some(true),
            },
        ])
        .await;
    assert!(run.has_request(1, |p| matches!(p, FrontendRequest::Trajectory)));
    assert!(run.has_request(2, |p| matches!(p, FrontendRequest::ToolList)));
    assert!(run.has_request(3, |p| matches!(p, FrontendRequest::Hooks)));
    assert!(
        run.has_request(
            4,
            |p| matches!(p, FrontendRequest::MemoryShow { key } if key == "key-a")
        ),
        "MemoryShow key lost in dispatch: {run:?}"
    );
    assert!(
        run.has_request(5, |p| matches!(
            p,
            FrontendRequest::PermissionAskBeforeGit { enabled: None }
        )),
        "the None form (a read) must forward unchanged: {run:?}"
    );
    assert!(
        run.has_request(6, |p| matches!(
            p,
            FrontendRequest::PermissionAskBeforeGit {
                enabled: Some(true)
            }
        )),
        "the Some form (a write) must forward unchanged: {run:?}"
    );
    assert_eq!(
        run.requests().len(),
        6,
        "exactly the six query commands: {run:?}"
    );
}

/// KillAllChildren rides as a notification; SessionReset and DebugSet carry
/// their identity fields through the dispatch.
#[tokio::test]
async fn test_drive_forwards_admin_commands() {
    let run = FakeEngine::new()
        .drive(vec![
            ClientCommand::KillAllChildren,
            ClientCommand::SessionReset {
                req_id: RequestId(1),
                session_id: SessionId::new("s1"),
            },
            ClientCommand::DebugSet {
                req_id: RequestId(2),
                level: DebugLevel::Debug,
            },
        ])
        .await;
    assert!(
        run.sent.iter().any(|f| f.contains("session/kill_all")),
        "KillAllChildren forwarded a session/kill_all notification: {run:?}"
    );
    assert!(
        run.has_request(
            1,
            |p| matches!(p, FrontendRequest::SessionReset { session_id } if session_id.0 == "s1")
        ),
        "SessionReset sid lost in dispatch: {run:?}"
    );
    assert!(
        run.has_request(2, |p| matches!(
            p,
            FrontendRequest::DebugSet {
                level: DebugLevel::Debug
            }
        )),
        "DebugSet level lost in dispatch: {run:?}"
    );
    assert_eq!(
        run.requests().len(),
        2,
        "exactly the two admin requests: {run:?}"
    );
}

/// The remaining permission and skill queries forward with their identity
/// fields: the rules list, the skills list, a body request that must carry
/// the skill name, and a working-dir removal that must carry the exact path.
#[tokio::test]
async fn test_drive_forwards_config_queries() {
    let run = FakeEngine::new()
        .drive(vec![
            ClientCommand::PermissionRulesQuery {
                req_id: RequestId(1),
            },
            ClientCommand::SkillsQuery {
                req_id: RequestId(2),
            },
            ClientCommand::SkillBodyQuery {
                req_id: RequestId(3),
                name: "deploy".into(),
            },
            ClientCommand::PermissionRemoveDirQuery {
                req_id: RequestId(4),
                path: "/work".into(),
            },
        ])
        .await;
    assert!(
        run.has_request(1, |p| matches!(p, FrontendRequest::PermissionRules)),
        "rules query lost in dispatch: {run:?}"
    );
    assert!(
        run.has_request(2, |p| matches!(p, FrontendRequest::Skills)),
        "skills query lost in dispatch: {run:?}"
    );
    assert!(
        run.has_request(
            3,
            |p| matches!(p, FrontendRequest::SkillBody { name } if name == "deploy")
        ),
        "body query lost its skill name in dispatch: {run:?}"
    );
    assert!(
        run.has_request(
            4,
            |p| matches!(p, FrontendRequest::PermissionRemoveWorkingDir { path } if path == "/work")
        ),
        "dir removal lost its path in dispatch: {run:?}"
    );
    assert_eq!(
        run.requests().len(),
        4,
        "exactly the four config queries: {run:?}"
    );
}

/// Modeled events translate with identity intact; an event kind the driver
/// does not model is skipped without ending the stream (the frames after it
/// still arrive).
#[tokio::test]
async fn test_drive_translates_events() {
    let mut engine = FakeEngine::new();
    engine.event(FrontendEvent::QueuedInputCommitted {
        inputs: vec![QueuedInput::new("queued text")],
    });
    engine.event(FrontendEvent::MemoryChanged {
        id: MemoryChangeId("m1".into()),
        origin: MemoryChangeOrigin::AutoMemory,
        causality: MemoryChangeCausality::ThisTurn,
        changes: vec![MemoryChange {
            key: "topic".into(),
            operation: MemoryOperation::Created,
            scope: MemoryChangeScope::Auto,
        }],
    });
    engine.event(FrontendEvent::SystemLine {
        text: "notice".into(),
    });
    engine.event(FrontendEvent::Metrics {
        tokens: 10,
        cache_hit_ratio: 0.5,
    });
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Event(ServerEvent::QueuedInputCommitted { inputs })
                if inputs.len() == 1 && inputs[0].text == "queued text")
        ),
        "queue commit identity lost: {run:?}"
    );
    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Event(ServerEvent::MemoryChanged { id, changes, .. })
                if id.0 == "m1" && changes.len() == 1)
        ),
        "memory change identity lost: {run:?}"
    );
    assert!(
        run.msgs
            .iter()
            .any(|m| matches!(m, SessionMessage::Event(ServerEvent::SystemLine { text }) if text == "notice")),
        "system line text lost: {run:?}"
    );
    assert!(
        matches!(
            run.msgs.last(),
            Some(SessionMessage::Connection(ConnectionEvent::Lost { .. }))
        ),
        "the terminal read error ends the driver: {run:?}"
    );
    // the Metrics event is skipped, not translated and not fatal
    assert_eq!(
        run.msgs.len(),
        3 + 1 + 1,
        "three events plus readiness and the death: {run:?}"
    );
}

/// Tool progress needs both the call id and the elapsed seconds; a missing
/// one drops the tick, and the call's limit and tail ride along when the
/// engine sent them.
#[tokio::test]
async fn test_drive_translates_tool_progress() {
    let mut engine = FakeEngine::new();
    engine.event(FrontendEvent::Acpx {
        notification: AcpxNotification::new(
            AcpxMethod::ToolProgress,
            serde_json::json!({
                "call_id": "call-7",
                "elapsed_secs": 4,
                "timeout_secs": 120,
                "tail": ["4 of 50", "5 of 50"],
            }),
        ),
    });
    engine.event(FrontendEvent::Acpx {
        notification: AcpxNotification::new(
            AcpxMethod::ToolProgress,
            serde_json::json!({"call_id": "call-8", "elapsed_secs": 2}),
        ),
    });
    engine.event(FrontendEvent::Acpx {
        notification: AcpxNotification::new(
            AcpxMethod::ToolProgress,
            serde_json::json!({"call_id": "call-9"}),
        ),
    });
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Event(ServerEvent::ToolProgress { call_id, elapsed_secs, timeout_secs: Some(120), tail })
                if call_id == "call-7" && *elapsed_secs == 4 && tail.len() == 2)
        ),
        "full progress tick lost its fields: {run:?}"
    );
    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Event(ServerEvent::ToolProgress { call_id, timeout_secs: None, .. })
                if call_id == "call-8")
        ),
        "a tick without a declared limit must read as None: {run:?}"
    );
    assert!(
        !run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Event(ServerEvent::ToolProgress { call_id, .. }) if call_id == "call-9")
        ),
        "a tick without elapsed_secs must be dropped, not half-built: {run:?}"
    );
    assert_eq!(
        run.msgs.len(),
        2 + 1 + 1,
        "two ticks plus readiness and the death: {run:?}"
    );
}

/// Core responses translate with their fields intact; Ack carries no
/// payload but keeps the request id it answers.
#[tokio::test]
async fn test_drive_translates_core_responses() {
    let mut engine = FakeEngine::new();
    engine.response(ResponsePayload::Ack);
    engine.response(ResponsePayload::Status(StatusSnapshot::default()));
    engine.response(ResponsePayload::RunErr(RunError {
        category: "provider".into(),
        message: "exhausted".into(),
    }));
    engine.response(ResponsePayload::Error(ProtocolError::new(
        ErrorCategory::InvalidRequest,
        "bad verb",
        false,
    )));
    engine.response(ResponsePayload::Trajectory(TrajectoryResponse {
        entries: Vec::new(),
        redundant: Vec::new(),
        unknown_count: 0,
    }));
    engine.response(ResponsePayload::Context(ContextBreakdown::default()));
    engine.response(ResponsePayload::Compact(CompactReply::new(
        false, 0, "m0", None, None,
    )));
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(
        run.msgs
            .iter()
            .any(|m| matches!(m, SessionMessage::Response { response: ServerResponse::Done { result: Err(e) }, .. }
                if e.category == "provider" && e.message == "exhausted")),
        "run error must surface as Done with both fields: {run:?}"
    );
    assert!(
        run.msgs
            .iter()
            .any(|m| matches!(m, SessionMessage::Response { response: ServerResponse::Error { message }, .. }
                if message.contains("bad verb"))),
        "protocol error must carry the message: {run:?}"
    );
    assert!(run.msgs.iter().any(|m| matches!(
        m,
        SessionMessage::Response {
            response: ServerResponse::Status { .. },
            ..
        }
    )));
    assert!(run.msgs.iter().any(|m| matches!(
        m,
        SessionMessage::Response {
            response: ServerResponse::Trajectory { .. },
            ..
        }
    )));
    assert!(run.msgs.iter().any(|m| matches!(
        m,
        SessionMessage::Response {
            response: ServerResponse::Context { .. },
            ..
        }
    )));
    assert!(run.msgs.iter().any(|m| matches!(
        m,
        SessionMessage::Response {
            response: ServerResponse::Compact { .. },
            ..
        }
    )));
    assert!(
        run.msgs.iter().any(|m| matches!(
            m,
            SessionMessage::Response {
                request: RequestId(1),
                response: ServerResponse::Ack
            }
        )),
        "the first reply is the Ack, and it keeps its request id: {run:?}"
    );
    assert_eq!(
        run.msgs.len(),
        7 + 1 + 1,
        "seven responses translate, plus readiness and the death: {run:?}"
    );
}

/// Permission and debug answers translate with their identity fields.
#[tokio::test]
async fn test_drive_translates_permissions() {
    let mut engine = FakeEngine::new();
    engine.response(ResponsePayload::PermissionMode(PermissionMode::Auto));
    engine.response(ResponsePayload::PermissionRules(vec![
        PermissionRule::default(),
    ]));
    engine.response(ResponsePayload::PermissionWorkingDirs(vec!["/work".into()]));
    engine.response(ResponsePayload::PermissionAskBeforeGit(true));
    engine.response(ResponsePayload::Debug(DebugState {
        enabled: true,
        path: "/tmp/houyi.log".into(),
    }));
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(run.msgs.iter().any(|m| matches!(
        m,
        SessionMessage::Response {
            response: ServerResponse::PermissionMode { .. },
            ..
        }
    )));
    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Response { response: ServerResponse::PermissionRules { rules }, .. } if rules.len() == 1)
        )
    );
    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::PermissionDirs { dirs, .. }, .. }
            if dirs.as_slice() == ["/work"])
    ));
    assert!(run.msgs.iter().any(|m| matches!(
        m,
        SessionMessage::Response {
            response: ServerResponse::PermissionAskBeforeGit { enabled: true },
            ..
        }
    )));
    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::Debug { state }, .. }
            if state.enabled && state.path == "/tmp/houyi.log")
    ));
    assert_eq!(
        run.msgs.len(),
        5 + 1 + 1,
        "five answers plus readiness and the death: {run:?}"
    );
}

/// Tool, agent, child, hook, and skill listings translate with their
/// entries intact, and a skill body reply carries its text onto the
/// response the pane fills its open detail from.
#[tokio::test]
async fn test_drive_translates_catalog_responses() {
    let mut engine = FakeEngine::new();
    engine.response(ResponsePayload::Tools(vec![ToolEntry {
        name: "grep".into(),
        description: "search files".into(),
    }]));
    engine.response(ResponsePayload::Agents(vec![agent_entry(
        "explore",
        "fast search",
    )]));
    engine.response(ResponsePayload::ChildTranscript {
        child_sid: SessionId::new("c1"),
        frames: Vec::new(),
    });
    engine.response(ResponsePayload::Hooks(vec![HookEntry {
        name: "guard".into(),
        events: vec!["pre_tool".into()],
        source: "project".into(),
        fired: false,
        summary: String::new(),
        description: String::new(),
    }]));
    engine.response(ResponsePayload::Skills(vec![SkillEntry {
        name: "deploy".into(),
        description: "ship it".into(),
        origin: "user".into(),
        invocable: true,
        user_invocable: false,
        body_token_estimate: 12,
        usage: None,
    }]));
    engine.response(ResponsePayload::SkillBody(Some("ship it".into())));
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::Tools { tools }, .. }
            if tools.len() == 1 && tools[0].name == "grep")
    ));
    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Response { response: ServerResponse::Agents { entries }, .. }
                if entries.len() == 1 && entries[0].subagent_type == "explore")
        )
    );
    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::ChildTranscript { child_sid, frames }, .. }
            if child_sid == "c1" && frames.is_empty())
    ));
    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::Hooks { hooks }, .. }
            if hooks.len() == 1 && hooks[0].name == "guard")
    ));
    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::Skills { skills }, .. }
            if skills.len() == 1 && skills[0].name == "deploy")
    ));
    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::SkillBody { body }, .. }
            if body.as_deref() == Some("ship it"))
    ));
    assert_eq!(
        run.msgs.len(),
        6 + 1 + 1,
        "six replies plus readiness and the death: {run:?}"
    );
}

/// Memory answers translate; an absent memory key comes back as the None
/// half of the same message, and the reply keeps the req_id its request was
/// minted with.
#[tokio::test]
async fn test_drive_translates_memory_responses() {
    let mut engine = FakeEngine::new();
    engine.response(ResponsePayload::MemoryList(vec![MemorySummaryEntry {
        key: "topic".into(),
        description: "the topic".into(),
        source: "user".into(),
        scope: "project".into(),
        mtime_secs: 5,
        archived: false,
    }]));
    engine.response(ResponsePayload::MemoryShow(Some(MemoryDetail {
        key: "topic".into(),
        content: "body".into(),
        source: "user".into(),
        description: "the topic".into(),
        mtime_secs: 5,
    })));
    engine.response(ResponsePayload::MemoryShow(None));
    engine.response(ResponsePayload::ToggleState(ToggleState {
        auto_memory: true,
        auto_dream: false,
        recap: false,
        recap_idle_secs: 300,
        auto_approve_delay_secs: 5,
    }));
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Response { request: req_id, response: ServerResponse::MemoryList { entries } }
                if *req_id == RequestId(1) && entries.len() == 1)
        ),
        "memory list keeps its request identity: {run:?}"
    );
    assert!(
        run.msgs.iter().any(
            |m| matches!(m, SessionMessage::Response { response: ServerResponse::MemoryShow { entry: Some(d) }, .. }
                if d.key == "topic")
        ),
        "memory show carries the body: {run:?}"
    );
    assert!(
        run.msgs.iter().any(|m| matches!(
            m,
            SessionMessage::Response {
                response: ServerResponse::MemoryShow { entry: None },
                ..
            }
        )),
        "absent memory key must surface as None, not vanish: {run:?}"
    );
    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::MemoryToggleState { state }, .. }
            if state.auto_memory && !state.auto_dream)
    ));
    assert_eq!(
        run.msgs.len(),
        4 + 1 + 1,
        "four answers plus readiness and the death: {run:?}"
    );
}

/// Model answers translate, and the server's reverse trust request keeps
/// its own req_id so the reply can route back.
#[tokio::test]
async fn test_drive_translates_trust_ask() {
    let mut engine = FakeEngine::new();
    engine.response(ResponsePayload::ModelResult(ModelApplyResult {
        selected: ModelChoice::Explicit {
            id: "qwen3.7-max".into(),
        },
        applied: AppliedModel {
            id: "qwen3.7-max".into(),
            effort: None,
            speed: SpeedMode::Standard,
        },
        effective_from: EffectiveFrom::Immediate,
        persistence: PersistenceOutcome::Saved,
    }));
    engine.response(ResponsePayload::ModelInfo(ModelCatalog::default()));
    engine.reverse_request(
        90,
        ServerRequestPayload::TrustPrompt(TrustPrompt {
            project_path: "/proj".into(),
            risks: Vec::new(),
        }),
    );
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(run.msgs.iter().any(
        |m| matches!(m, SessionMessage::Response { response: ServerResponse::Model { result }, .. }
            if result.applied.id == "qwen3.7-max")
    ));
    assert!(run.msgs.iter().any(|m| matches!(
        m,
        SessionMessage::Response {
            response: ServerResponse::ModelInfo { .. },
            ..
        }
    )));
    assert!(
        run.msgs
            .iter()
            .any(|m| matches!(m, SessionMessage::Request { request: req_id, payload: ServerRequest::Trust { prompt } }
                if *req_id == RequestId(90) && prompt.project_path == "/proj")),
        "trust ask must carry the reverse req_id: {run:?}"
    );
    assert_eq!(
        run.msgs.len(),
        2 + 1 + 1 + 1,
        "two model answers, the trust ask, readiness, the death: {run:?}"
    );
}

/// A send failure after the handshake kills the driver with a send-failed
/// death message; swallowing it would leave the TUI waiting on a reply that
/// can never arrive.
#[tokio::test]
async fn test_send_failure_announces_death() {
    let run = FakeEngine::new()
        .fail_sends_after(1)
        .drive(vec![ClientCommand::StatusQuery {
            req_id: RequestId(1),
        }])
        .await;
    match run.msgs.last() {
        Some(SessionMessage::Connection(ConnectionEvent::Lost { cause: message, .. })) => {
            assert!(
                message.contains("send failed"),
                "expected a send-failed death, got: {message}"
            );
        }
        other => panic!("expected ConnectionLost, got {other:?}"),
    }
}

/// A message above the protocol's per-message byte bound is refused while it is
/// being encoded, so nothing was written and the connection is healthy. The
/// driver settles exactly that request and the next one still goes out;
/// reading the refusal as a carrier failure would end a live connection.
#[tokio::test]
async fn test_refused_send_settles_request() {
    let huge = "x".repeat(framing::MAX_MESSAGE_BYTES);
    let run = FakeEngine::new()
        .drive(vec![
            ClientCommand::SendMessage {
                req_id: RequestId(1),
                session_id: sid(),
                content: vec![ContentBlock::Text { text: huge }],
                disabled_skills: HashSet::new(),
            },
            ClientCommand::StatusQuery {
                req_id: RequestId(2),
            },
        ])
        .await;
    let refusal = run.msgs.iter().find_map(|m| match m {
        SessionMessage::Response {
            request,
            response: ServerResponse::Error { message },
        } if *request == RequestId(1) => Some(message.clone()),
        _ => None,
    });
    let message = refusal.expect("the refused request is completed as an error");
    assert!(
        message.contains(&framing::MAX_MESSAGE_BYTES.to_string()),
        "the refusal names the bound that tripped: {message}"
    );
    assert!(
        !run.has_request(1, |p| matches!(p, FrontendRequest::MessageSend { .. })),
        "the refused frame must never reach the carrier: {:?}",
        run.sent
    );
    assert!(
        run.has_request(2, |p| matches!(p, FrontendRequest::Status)),
        "the connection stays usable for the next request: {:?}",
        run.sent
    );
    assert!(
        !run.msgs
            .iter()
            .any(|m| matches!(m, SessionMessage::Connection(ConnectionEvent::Lost { .. }))),
        "a size refusal is not a connection loss: {:?}",
        run.msgs
    );
}

/// A send failure surfaces the not_sent list so the App can distinguish
/// requests the driver never attempted (not sent) from the one whose
/// write or flush broke (unknown). The driver drains one outbound at a
/// time, so the failed frame has no remaining queue tail; the list is
/// empty, and the failed frame itself is classified unknown (its id is
/// absent from the list).
#[tokio::test]
async fn test_send_failure_carries_unsent() {
    let run = FakeEngine::new()
        .fail_sends_after(1)
        .drive(vec![ClientCommand::StatusQuery {
            req_id: RequestId(1),
        }])
        .await;
    match run.msgs.last() {
        Some(SessionMessage::Connection(ConnectionEvent::Lost { not_sent, .. })) => {
            assert!(
                not_sent.is_empty(),
                "one-at-a-time drain leaves no queue tail, got {not_sent:?}"
            );
        }
        other => panic!("expected ConnectionLost, got {other:?}"),
    }
}

/// A transport write that breaks mid-frame classifies the attempted
/// request as unknown, not not sent: the carrier may have delivered a
/// partial or complete frame before failing. The failed frame's id
/// must not appear in the not_sent list (it was attempted), and the
/// Lost cause must carry "send failed".
#[tokio::test]
async fn test_write_breaks_mid_frame() {
    let run = FakeEngine::new()
        .fail_sends_after(1)
        .drive(vec![ClientCommand::StatusQuery {
            req_id: RequestId(5),
        }])
        .await;
    let lost = run
        .msgs
        .iter()
        .find(|m| matches!(m, SessionMessage::Connection(ConnectionEvent::Lost { .. })));
    let Some(SessionMessage::Connection(ConnectionEvent::Lost { cause, not_sent })) = lost else {
        panic!("expected a Lost event, got {:?}", run.msgs.last());
    };
    assert!(
        cause.contains("send failed"),
        "the death must carry a send-failed cause, got {cause}"
    );
    assert!(
        !not_sent.contains(&RequestId(5)),
        "the attempted frame is unknown, not not sent: {not_sent:?}"
    );
}

/// Dropping a SessionConnection aborts the driver task (Drop calls
/// handle.abort) rather than orphaning it. A driver stuck in a transport
/// await that never resolves is reclaimable: abort stops the task at its
/// yield point and the runtime drops the future.
#[tokio::test]
async fn test_drop_reclaims_driver() {
    struct StuckTransport;
    impl houyicoder_client::Transport for StuckTransport {
        fn send_frame(
            &mut self,
            _frame: &str,
        ) -> houyicoder_async::PFut<'_, Result<(), ProtocolError>> {
            Box::pin(async { Ok(()) })
        }
        fn recv_frame(
            &mut self,
        ) -> houyicoder_async::PFut<'_, Result<Option<String>, ProtocolError>> {
            Box::pin(pending())
        }
    }
    let runtime = shared_runtime();
    let client = Client::new(Box::new(StuckTransport));
    let (cmd_tx, cmd_rx) = unbounded_channel::<ClientCommand>();
    let (agent_tx, _agent_rx) = channel::<SessionMessage>();
    let handle = runtime.spawn(drive_client(client, cmd_rx, AgentSender::new(agent_tx)));
    // The driver is stuck in connect().await (recv_frame never resolves).
    // Drop the command sender (what SessionConnection Drop does) and abort
    // the handle (what SessionConnection Drop does next).
    drop(cmd_tx);
    handle.abort();
    // An aborted task resolves to Err(JoinError) deterministically — no
    // polling loop needed. The timeout is a safety bound, not a sleep.
    match timeout(Duration::from_millis(500), handle).await {
        Ok(_) => {}
        Err(_) => panic!("driver was not reclaimed within 500ms after abort"),
    }
}

/// A tool call's argument fragments reach the event loop under their own
/// server event, so the row can tell a writing model from a stalled one.
#[tokio::test]
async fn test_drive_translates_tool_input() {
    let mut engine = FakeEngine::new();
    engine.event(FrontendEvent::Acpx {
        notification: AcpxNotification::new(
            AcpxMethod::LlmToolInputDelta,
            serde_json::json!({"text": "{\"path\":"}),
        ),
    });
    engine.event(FrontendEvent::Acpx {
        notification: AcpxNotification::new(AcpxMethod::LlmToolInputDelta, serde_json::json!({})),
    });
    engine.close();
    let run = engine.drive(Vec::new()).await;

    assert!(
        run.msgs.iter().any(|m| matches!(
            m,
            SessionMessage::Event(ServerEvent::ToolInputDelta { text }) if text == "{\"path\":"
        )),
        "the argument fragment reaches the event loop: {run:?}"
    );
    assert!(
        !run.msgs.iter().any(|m| matches!(
            m,
            SessionMessage::Event(ServerEvent::ToolInputDelta { text }) if text.is_empty()
        )),
        "a notification without text is dropped, not half-built: {run:?}"
    );
}
