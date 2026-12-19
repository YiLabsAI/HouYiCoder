//! Routing and isolation tests for the connection-level session registry.
//! Servers share one transport, but each session runs on its own task, so a
//! frame routes to the session it names and a response wakes its waiter.

use std::sync::Arc;
use std::time::Duration;

use houyicoder_async::bus::MessageBus;
use houyicoder_context::SessionId;
use houyicoder_core::agent::multi_agent::bus_types::{
    AgentBus, BusMessage, ChildDescriptor, ChildRunMode, global_progress_topic,
    permission_request_topic,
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
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio::time::timeout;

use crate::acp::adapter::AcpAdapter;
use crate::acp::registry::{InboundFrame, SessionRegistry};
use crate::acp::server::AcpServer;
use crate::acp::transport::{AcpPeer, from_line_channels};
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

/// A peer over in-memory channels, with the two client-side ends.
fn peer_pair() -> (AcpPeer, mpsc::Sender<String>, mpsc::Receiver<String>) {
    let (client_tx, server_rx) = mpsc::channel::<String>(64);
    let (server_tx, client_rx) = mpsc::channel::<String>(64);
    let transport = from_line_channels(server_rx, server_tx);
    (transport.peer(), client_tx, client_rx)
}

/// Serve the given sessions on one connection: the dispatch loop is the only
/// reader, and each registered server runs on its own task.
fn spawn_registry(
    sessions: Vec<AcpServer>,
) -> (
    JoinHandle<Result<(), ProtocolError>>,
    mpsc::Sender<String>,
    mpsc::Receiver<String>,
) {
    let (client_tx, server_rx) = mpsc::channel::<String>(64);
    let (server_tx, client_rx) = mpsc::channel::<String>(64);
    let mut transport = from_line_channels(server_rx, server_tx);
    let peer = transport.peer();
    let handle = tokio::spawn(async move {
        let mut registry = SessionRegistry::new();
        for server in sessions {
            registry.register(server, peer.clone());
        }
        let mut inbound = transport.take_inbound().expect("fresh transport");
        while let Some(frame) = inbound.next_frame().await {
            registry.route_frame(&peer, frame).await?;
        }
        drop(registry);
        Ok(())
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

/// Wait until a session task on the bus subscribes to a topic, so a
/// broadcast published next is not dropped for lack of a receiver.
async fn wait_for_subscriber(bus: &AgentBus, topic: &str) {
    timeout(Duration::from_secs(2), async {
        loop {
            if bus.receiver_count(topic) > 0 {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a session task subscribes to the bus topic");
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
    let (peer, _client_tx, _client_rx) = peer_pair();
    let mut registry = SessionRegistry::new();
    assert!(registry.is_empty(), "a new registry hosts no session");
    registry.register(server_with_session(a), peer);
    assert_eq!(registry.len(), 1, "one session registered");
    assert!(registry.contains(a), "the registered session is found");
    assert!(
        !registry.contains(stranger),
        "an unregistered id is not found"
    );
}

/// A child permission ask published on a live session's bus wakes that
/// session's own task, which delivers the ask to the client and waits for the
/// answer without blocking the connection's dispatch loop.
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

    let (handle, tx, mut client_rx) = spawn_registry(vec![server]);

    // The bus receiver is created on the first idle wait, so wait until the
    // session task subscribes before publishing (a broadcast has no backlog
    // for a fresh receiver).
    wait_for_subscriber(&bus, permission_request_topic()).await;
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
    send(&tx, &reply).await;

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A response frame reaches the waiter that registered its id, even when the
/// waiter belongs to a session task rather than the dispatch loop. A second
/// response for the same id has no waiter and is dropped.
#[tokio::test]
async fn test_response_wakes_waiter() {
    let (client_tx, server_rx) = mpsc::channel::<String>(8);
    let (server_tx, _client_rx) = mpsc::channel::<String>(8);
    let mut transport = from_line_channels(server_rx, server_tx);
    let peer = transport.peer();
    let waiter: oneshot::Receiver<AcpResponse> = peer.expect_response(42);

    let mut registry = SessionRegistry::new();
    let mut inbound = transport.take_inbound().expect("fresh transport");
    let frame = InboundFrame::Response(AcpResponse::ok(
        serde_json::from_value(json!(42)).expect("id"),
        json!({}),
    ));
    registry
        .route_frame(&peer, frame)
        .await
        .expect("a response routes without error");
    timeout(Duration::from_secs(1), waiter)
        .await
        .expect("the waiter woke")
        .expect("the response arrived");

    let orphan = InboundFrame::Response(AcpResponse::ok(
        serde_json::from_value(json!(43)).expect("id"),
        json!({}),
    ));
    registry
        .route_frame(&peer, orphan)
        .await
        .expect("a stray response is accepted");
    drop(client_tx);
    assert!(inbound.next_frame().await.is_none(), "the peer closed");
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

/// Closing a registered session stops its task and records one fewer live
/// session, so a bare frame once again resolves to the only session left. A
/// second close of the same id changes nothing.
#[tokio::test]
async fn test_close_records_fewer_sessions() {
    let (peer, _client_tx, _client_rx) = peer_pair();
    let mut registry = SessionRegistry::new();
    let a = SessionId::new();
    let b = SessionId::new();
    registry.register(server_with_session(a), peer.clone());
    registry.register(server_with_session(b), peer);
    assert_eq!(registry.len(), 2, "both sessions are registered");

    assert!(registry.close(a).await, "a live session closes");
    assert_eq!(registry.len(), 1, "the close drops the session");
    assert!(
        !registry.close(a).await,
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
#[tokio::test]
async fn test_bare_steer_needs_single() {
    let (peer, _client_tx, _client_rx) = peer_pair();
    let a = SessionId::new();
    let mut registry = SessionRegistry::new();
    registry.register(server_with_session(a), peer.clone());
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
    registry.register(server_with_session(b), peer);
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

/// A protocol-level cancel names no session, so the registry hands it to every
/// live session; each matches it against the prompt id it runs, and both stay
/// able to answer a later prompt.
#[tokio::test]
async fn test_cancel_request_reaches_all() {
    let a = SessionId::new();
    let b = SessionId::new();
    let (handle, tx, mut rx) = spawn_registry(vec![server_with_session(a), server_with_session(b)]);

    send(
        &tx,
        &AcpNotification::new("$/cancel_request", json!({ "requestId": 1 })),
    )
    .await;
    send(&tx, &prompt_request(a, 3)).await;
    let a_frames = wait_for_result(&mut rx, 3).await;
    assert!(
        a_frames.iter().any(|f| f.contains("user_message_chunk")),
        "session a still answers after the broadcast"
    );
    send(&tx, &prompt_request(b, 4)).await;
    let b_frames = wait_for_result(&mut rx, 4).await;
    assert!(
        b_frames.iter().any(|f| f.contains("user_message_chunk")),
        "session b still answers after the broadcast"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A cancel request with no session live has nothing to reach and is accepted
/// quietly, so the dispatch loop keeps serving.
#[tokio::test]
async fn test_cancel_request_without_sessions() {
    let (handle, tx, _rx) = spawn_registry(Vec::new());
    send(
        &tx,
        &AcpNotification::new("$/cancel_request", json!({ "requestId": 1 })),
    )
    .await;
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A background child announced between prompts reaches the client while the
/// session's own task is idle: the card does not wait for a prompt to start a
/// turn.
#[tokio::test]
async fn test_idle_streams_child_card() {
    let session = SessionId::new();
    let child = SessionId::new();
    let bus: Arc<AgentBus> = Arc::new(Default::default());
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let server = AcpServer::new(adapter, runner(), Arc::new(DefaultModeGate::new()), session)
        .with_bus(Some(bus.clone()))
        .with_client_subagents(true);
    let (handle, _tx, mut client_rx) = spawn_registry(vec![server]);

    // The subagent feed subscribes when the server is built. Confirm its
    // receiver is on the progress topic before publishing.
    wait_for_subscriber(&bus, global_progress_topic()).await;
    bus.publish(
        global_progress_topic(),
        BusMessage::ChildStarted {
            child: ChildDescriptor {
                agent_id: child.to_string(),
                agent_type: "explore".into(),
                description: "read the cache".into(),
                run_mode: ChildRunMode::Foreground,
                backend: None,
                parent_call: "call-1".into(),
            },
        },
    );

    let frame = timeout(Duration::from_secs(2), client_rx.recv())
        .await
        .expect("the card reaches the client while idle")
        .expect("a frame");
    assert!(
        frame.contains("subagent_update") && frame.contains(&session.to_string()),
        "the card names the parent session: {frame}"
    );
    drop(_tx);
    handle.await.expect("join").expect("clean close");
}
