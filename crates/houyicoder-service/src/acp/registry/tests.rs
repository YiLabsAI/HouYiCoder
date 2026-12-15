//! Routing and isolation tests for the connection-level session registry.
//! Two servers over one pump: each frame routes to the session it names, and a
//! prompt on one session never reaches the other.

use std::sync::Arc;
use std::time::Duration;

use houyicoder_async::bus::MessageBus;
use houyicoder_context::SessionId;
use houyicoder_core::agent::multi_agent::bus_types::{
    AgentBus, BusMessage, permission_request_topic,
};
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{Runner, ToolRegistry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_protocol::acp_wire::AcpNotification;
use houyicoder_protocol::acp_wire::AcpRequest;
use houyicoder_protocol::acp_wire::{
    AcpResponse, RequestPermissionOutcome, RequestPermissionResponse, SelectedPermissionOutcome,
};
use houyicoder_protocol::acpx::{AcpxCapabilities, SESSION_STEER};
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::framing::encode;
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::acp::adapter::AcpAdapter;
use crate::acp::pump::from_line_channels;
use crate::acp::registry::{InboundFrame, NextEvent, SessionRegistry};
use crate::acp::server::{AcpServer, IdleEvent};
use crate::lifecycle::SessionLeaseStore;

fn runner() -> Arc<Runner> {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    Arc::new(Runner::new(
        store,
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    ))
}

fn server_with_session(session: SessionId) -> AcpServer {
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    AcpServer::new(adapter, runner(), Arc::new(DefaultModeGate::new()), session)
}

fn spawn_registry(
    sessions: Vec<AcpServer>,
) -> (
    JoinHandle<Result<(), ProtocolError>>,
    mpsc::Sender<String>,
    mpsc::Receiver<String>,
) {
    let (client_tx, server_rx) = mpsc::channel::<String>(64);
    let (server_tx, client_rx) = mpsc::channel::<String>(64);
    let mut io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move {
        let mut registry = SessionRegistry::new();
        for server in sessions {
            registry.register(server);
        }
        loop {
            match registry.next_event(&mut io).await {
                NextEvent::Frame(frame) => registry.route_frame(&mut io, frame).await?,
                NextEvent::Idle(id, event) => registry.handle_idle(&mut io, id, event).await?,
                NextEvent::Closed => return Ok(()),
            }
        }
    });
    (handle, client_tx, client_rx)
}

fn prompt_request(session: SessionId, id: i64) -> AcpRequest {
    AcpRequest::new(
        id,
        "session/prompt",
        json!({
            "sessionId": session.to_string(),
            "prompt": [{ "type": "text", "text": "go" }],
        }),
    )
}

async fn send(tx: &mpsc::Sender<String>, msg: &impl serde::Serialize) {
    let mut f = encode(msg).expect("encode");
    if !f.ends_with('\n') {
        f.push('\n');
    }
    tx.send(f).await.expect("send");
}

/// Read frames until the response with the given id arrives, returning every
/// frame seen (including the reply) so the caller can inspect session tags.
async fn wait_for_result(rx: &mut mpsc::Receiver<String>, id: i64) -> Vec<String> {
    let mut seen = Vec::new();
    loop {
        let frame = rx.recv().await.expect("frame");
        let is_reply = serde_json::from_str::<Value>(&frame)
            .ok()
            .and_then(|msg| msg.get("id").cloned())
            == Some(json!(id));
        seen.push(frame);
        if is_reply {
            return seen;
        }
    }
}

/// A prompt on each of two sessions is answered on that session: each echo
/// carries the matching session id, so a frame never crosses to the other.
#[tokio::test]
async fn test_registry_routes_by_session() {
    let a = SessionId::new();
    let b = SessionId::new();
    let (handle, tx, mut rx) = spawn_registry(vec![server_with_session(a), server_with_session(b)]);

    send(&tx, &prompt_request(a, 1)).await;
    let a_frames = wait_for_result(&mut rx, 1).await;
    let a_echo = a_frames
        .iter()
        .find(|f| f.contains("user_message_chunk"))
        .expect("session a echoed its prompt");
    assert!(
        a_echo.contains(&a.to_string()),
        "a's echo names session a: {a_echo}"
    );
    assert!(
        !a_echo.contains(&b.to_string()),
        "a's echo never names session b: {a_echo}"
    );

    send(&tx, &prompt_request(b, 2)).await;
    let b_frames = wait_for_result(&mut rx, 2).await;
    let b_echo = b_frames
        .iter()
        .find(|f| f.contains("user_message_chunk"))
        .expect("session b echoed its prompt");
    assert!(
        b_echo.contains(&b.to_string()),
        "b's echo names session b: {b_echo}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A prompt naming a session this connection never opened is answered with a
/// routing error, not run on some other session.
#[tokio::test]
async fn test_unknown_session_rejected() {
    let a = SessionId::new();
    let stranger = SessionId::new();
    let (handle, tx, mut rx) = spawn_registry(vec![server_with_session(a)]);

    send(&tx, &prompt_request(stranger, 7)).await;
    let frames = wait_for_result(&mut rx, 7).await;
    let reply = frames.last().expect("a reply");
    assert!(
        reply.contains("unknown session id"),
        "a prompt for an unopened session is rejected: {reply}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A frame with no session id is answered with a routing error rather than
/// silently dropped, so a client that forgot the id learns why.
#[tokio::test]
async fn test_unnamed_request_rejected() {
    let a = SessionId::new();
    let (handle, tx, mut rx) = spawn_registry(vec![server_with_session(a)]);

    let req = AcpRequest::new(
        9,
        "session/prompt",
        json!({ "prompt": [{ "type": "text", "text": "go" }] }),
    );
    send(&tx, &req).await;
    let frames = wait_for_result(&mut rx, 9).await;
    let reply = frames.last().expect("a reply");
    assert!(
        reply.contains("names no session"),
        "a prompt with no session id is rejected: {reply}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// The registry reports the sessions it hosts: contains names the registered
/// one and not a stranger, and the count tracks registration.
#[tokio::test]
async fn test_registry_tracks_membership() {
    let a = SessionId::new();
    let stranger = SessionId::new();
    let mut registry = SessionRegistry::new();
    assert!(registry.is_empty(), "a new registry hosts no session");
    registry.register(server_with_session(a));
    assert_eq!(registry.len(), 1, "one session registered");
    assert!(registry.contains(a), "the registered session is found");
    assert!(
        !registry.contains(stranger),
        "an unregistered id is not found"
    );
}

/// With no session registered the registry has nothing to service but the
/// pump, so the next event is the frame it reads.
#[tokio::test]
async fn test_next_event_reads_frame() {
    let (client_tx, server_rx) = mpsc::channel::<String>(8);
    let (server_tx, _client_rx) = mpsc::channel::<String>(8);
    let mut io = from_line_channels(server_rx, server_tx);
    let mut registry = SessionRegistry::new();
    send(&client_tx, &prompt_request(SessionId::new(), 1)).await;
    match registry.next_event(&mut io).await {
        NextEvent::Frame(_) => {}
        other => panic!("expected the frame branch, got {}", event_name(&other)),
    }
}

/// When the client closes its send side with no session live, the registry
/// reports the close rather than hanging.
#[tokio::test]
async fn test_next_event_reports_close() {
    let (client_tx, server_rx) = mpsc::channel::<String>(8);
    let (server_tx, _client_rx) = mpsc::channel::<String>(8);
    let mut io = from_line_channels(server_rx, server_tx);
    let mut registry = SessionRegistry::new();
    drop(client_tx);
    match registry.next_event(&mut io).await {
        NextEvent::Closed => {}
        other => panic!("expected the closed branch, got {}", event_name(&other)),
    }
}

/// Servicing an idle event for a session that is not registered is a no-op
/// rather than an error, so a session that closed between the wake and the
/// service call does not fail the connection.
#[tokio::test]
async fn test_handle_idle_absent_session() {
    let (client_tx, server_rx) = mpsc::channel::<String>(8);
    let (server_tx, _client_rx) = mpsc::channel::<String>(8);
    let mut io = from_line_channels(server_rx, server_tx);
    let mut registry = SessionRegistry::new();
    let absent = SessionId::new();
    let event = IdleEvent::ChildPermission(BusMessage::PermissionResponse {
        call_id: "x".into(),
        approved: false,
        updated_input: None,
        scope: "once".into(),
    });
    let result = registry.handle_idle(&mut io, absent, event).await;
    assert!(result.is_ok(), "an absent session's idle event is dropped");
    drop(client_tx);
}

fn event_name(event: &NextEvent) -> &'static str {
    match event {
        NextEvent::Frame(_) => "frame",
        NextEvent::Idle(_, _) => "idle",
        NextEvent::Closed => "closed",
    }
}

/// A child permission ask published on a live session's bus wakes the registry
/// on that session's idle branch, and servicing it delivers the ask to the
/// client. This drives next_event's idle branch and handle_idle's success path,
/// not only the absent-session no-op.
#[tokio::test]
async fn test_registry_serves_child_ask() {
    let session = SessionId::new();
    let bus: Arc<AgentBus> = Arc::new(Default::default());
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let server = AcpServer::new(adapter, runner(), Arc::new(DefaultModeGate::new()), session)
        .with_bus(Some(bus.clone()));

    let (client_tx, server_rx) = mpsc::channel::<String>(64);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(64);
    let mut io = from_line_channels(server_rx, server_tx);
    let mut registry = SessionRegistry::new();
    registry.register(server);

    // The bus receiver is created on the first idle wait, so warm it with a
    // wait that times out: the subscription then exists and the later publish
    // is not missed (a broadcast has no backlog for a fresh receiver).
    drop(timeout(Duration::from_millis(50), registry.next_event(&mut io)).await);

    bus.publish(
        permission_request_topic(),
        BusMessage::PermissionRequest {
            child_id: "c1".into(),
            subagent_type: "explore".into(),
            call_id: "call-1".into(),
            tool: "bash".into(),
            input: json!({"command": "echo"}),
            reason: None,
        },
    );

    let event = timeout(Duration::from_secs(2), registry.next_event(&mut io))
        .await
        .expect("an idle event wakes the registry");
    let NextEvent::Idle(id, event) = event else {
        panic!("expected an idle event, got {}", event_name(&event));
    };
    assert_eq!(id, session, "the idle event names the session it came from");

    // Servicing a child ask blocks until the client answers, so drive it on a
    // task, read the ask off the wire, and complete it.
    let route = tokio::spawn(async move { registry.handle_idle(&mut io, id, event).await });
    let frame = timeout(Duration::from_secs(2), client_rx.recv())
        .await
        .expect("the ask reaches the client")
        .expect("a frame");
    assert!(
        frame.contains("session/request_permission"),
        "the client received a permission ask: {frame}"
    );
    let ask_id = serde_json::from_str::<Value>(&frame)
        .ok()
        .and_then(|v| {
            v.get("id")
                .cloned()
                .map(|id| serde_json::from_value(id).ok())
        })
        .flatten()
        .expect("the ask carries an id");
    let reply = AcpResponse::ok(
        ask_id,
        serde_json::to_value(RequestPermissionResponse {
            outcome: RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
                option_id: "allow_once".into(),
                meta: None,
            }),
            meta: None,
        })
        .expect("permission response serializes"),
    );
    send(&client_tx, &reply).await;
    timeout(Duration::from_secs(2), route)
        .await
        .expect("servicing completes once answered")
        .expect("join")
        .expect("servicing the ask succeeds");
}

/// A response frame with no live waiter is accepted rather than failing the
/// connection: a turn reads its own reverse responses inline, so a stray one
/// reaching the router is logged and dropped.
#[tokio::test]
async fn test_registry_accepts_stray_response() {
    let a = SessionId::new();
    let (handle, tx, _rx) = spawn_registry(vec![server_with_session(a)]);
    let resp: Value = json!({ "jsonrpc": "2.0", "id": 42, "result": {} });
    let mut line = serde_json::to_string(&resp).expect("encode");
    line.push('\n');
    tx.send(line).await.expect("send");

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A line that parses as neither a request, a response, nor a notification is
/// answered with a parse error rather than dropped, so a client sees why its
/// frame was refused.
#[tokio::test]
async fn test_registry_rejects_unparsable() {
    let a = SessionId::new();
    let (handle, tx, mut rx) = spawn_registry(vec![server_with_session(a)]);
    tx.send("{ this is not json\n".to_string())
        .await
        .expect("send");

    let frame = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("a reply arrives")
        .expect("a frame");
    assert!(
        frame.contains("parse") || frame.contains("-32700"),
        "an unparsable line is answered with a parse error: {frame}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// Closing a registered session drops its server and records one fewer live
/// session, so a bare frame once again resolves to the only session left. A
/// second close of the same id changes nothing, which the count floors at zero
/// to keep it safe.
#[tokio::test]
async fn test_close_records_fewer_sessions() {
    let mut registry = SessionRegistry::new();
    let a = SessionId::new();
    let b = SessionId::new();
    registry.register(server_with_session(a));
    registry.register(server_with_session(b));
    assert_eq!(registry.len(), 2, "both sessions are registered");

    assert!(registry.close(a).is_some(), "a live session closes");
    assert_eq!(registry.len(), 1, "the close drops the server");
    assert!(
        registry.close(a).is_none(),
        "a second close of the same id changes nothing"
    );
    assert_eq!(
        registry.len(),
        1,
        "the count is unchanged by a doubled close"
    );
}

/// A steering notification without a session id reaches the one live session,
/// in either accepted form, and is left unnamed when two are live: the text
/// has no unambiguous owner to steer.
#[test]
fn test_bare_steer_needs_single() {
    let a = SessionId::new();
    let mut registry = SessionRegistry::new();
    registry.register(server_with_session(a));
    for method in ["session/inject", SESSION_STEER] {
        let frame = InboundFrame::Notification(AcpNotification::new(
            method,
            json!({ "text": "steer between turns" }),
        ));
        assert_eq!(
            registry.single_session(&frame),
            Some(a),
            "{method} with one live session resolves to it"
        );
    }
    let b = SessionId::new();
    registry.register(server_with_session(b));
    let frame = InboundFrame::Notification(AcpNotification::new(
        SESSION_STEER,
        json!({ "text": "steer between turns" }),
    ));
    assert_eq!(
        registry.single_session(&frame),
        None,
        "two live sessions make a bare steer ambiguous"
    );
}
