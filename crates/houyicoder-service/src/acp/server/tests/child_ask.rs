//! A child's reverse-request card: who it is addressed to, and what a
//! closing client publishes on the child's behalf.

use super::*;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};

/// A child's permission ask is addressed to the child session, and the
/// announcement the client needs first is flushed ahead of it.
#[tokio::test]
async fn test_child_ask_names_child() {
    let session = SessionId::new();
    let child = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let bus: Arc<AgentBus> = Arc::new(Default::default());
    let mut resp_rx = bus.subscribe(&permission_response_topic(&child.to_string(), "call-1"));
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let mut server = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session)
        .with_client_subagents(true)
        .with_bus(Some(bus.clone()));
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    // The spawn path announces the child before its first turn, so the
    // announcement is already on the bus when the ask is routed.
    let child_started = BusMessage::ChildStarted {
        child: ChildDescriptor {
            agent_id: child.to_string(),
            agent_type: "explore".into(),
            description: "check the tests".into(),
            run_mode: ChildRunMode::Foreground,
            backend: None,
            parent_call: "call-1".into(),
        },
    };
    MessageBus::publish(bus.as_ref(), global_progress_topic(), child_started);
    // An update already on the bus before the ask rides the same flush, so
    // the child's own frame also precedes the request it belongs to.
    MessageBus::publish(
        bus.as_ref(),
        global_child_update_topic(),
        BusMessage::ChildUpdate {
            child_id: child.to_string(),
            update: Box::new(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                ContentBlock::Text {
                    text: "mid-run output".to_string(),
                },
            ))),
        },
    );
    let msg = BusMessage::PermissionRequest {
        child_id: child.to_string(),
        subagent_type: "explore".into(),
        call_id: "call-1".into(),
        tool: "bash".into(),
        input: json!({"command": "echo"}),
        reason: None,
    };
    let route = tokio::spawn(async move { server.route_child_permission(&mut io, msg).await });
    let announcement: Value =
        serde_json::from_str(&recv(&mut client_rx).await).expect("announcement parses");
    assert_eq!(announcement["method"], "session/update");
    assert_eq!(
        announcement["params"]["sessionId"],
        json!(session.to_string()),
        "the announcement rides the parent session"
    );
    let ask = recv_ask(&mut client_rx).await;
    let params = ask.params.expect("ask carries params");
    assert_eq!(params["sessionId"], json!(child.to_string()));
    send(&client_tx, &allow_once(ask.id.clone())).await;
    timeout(Duration::from_secs(2), route)
        .await
        .expect("route completes")
        .expect("join")
        .expect("route ok");
    let published = timeout(Duration::from_secs(2), resp_rx.recv())
        .await
        .expect("verdict published")
        .expect("recv ok");
    match published {
        BusMessage::PermissionResponse { approved, .. } => assert!(approved),
        _ => panic!("expected a permission response"),
    }
}

/// A client that never declared child threads gets the ask on the parent
/// session, because it has no thread to render it in.
#[tokio::test]
async fn test_child_ask_undeclared_parent() {
    let session = SessionId::new();
    let child = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let bus: Arc<AgentBus> = Arc::new(Default::default());
    let _resp_rx = bus.subscribe(&permission_response_topic(&child.to_string(), "call-1"));
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let mut server = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session)
        .with_bus(Some(bus.clone()));
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    let msg = BusMessage::PermissionRequest {
        child_id: child.to_string(),
        subagent_type: "explore".into(),
        call_id: "call-1".into(),
        tool: "bash".into(),
        input: json!({"command": "echo"}),
        reason: None,
    };
    let route = tokio::spawn(async move { server.route_child_permission(&mut io, msg).await });
    let ask = recv_ask(&mut client_rx).await;
    let params = ask.params.expect("ask carries params");
    assert_eq!(params["sessionId"], json!(session.to_string()));
    send(&client_tx, &allow_once(ask.id.clone())).await;
    timeout(Duration::from_secs(2), route)
        .await
        .expect("route completes")
        .expect("join")
        .expect("route ok");
}

/// A client that closes while a child card is pending publishes a deny so the
/// child resumes, and the route returns the wire error.
#[tokio::test]
async fn test_child_ask_close_denies() {
    let session = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let bus: Arc<AgentBus> = Arc::new(Default::default());
    let mut resp_rx = bus.subscribe(&permission_response_topic("c1", "call-1"));
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let mut server = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session)
        .with_bus(Some(bus.clone()));
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    let msg = BusMessage::PermissionRequest {
        child_id: "c1".into(),
        subagent_type: "explore".into(),
        call_id: "call-1".into(),
        tool: "bash".into(),
        input: json!({"command": "echo"}),
        reason: None,
    };
    let route = tokio::spawn(async move { server.route_child_permission(&mut io, msg).await });
    let _ask = recv_ask(&mut client_rx).await;
    // Closing the client makes the next frame read return None, so the ask
    // fails and the child gets a deny.
    drop(client_tx);
    let result = timeout(Duration::from_secs(2), route)
        .await
        .expect("route completes")
        .expect("join");
    assert!(result.is_err(), "route returns the wire error on close");
    let published = timeout(Duration::from_secs(2), resp_rx.recv())
        .await
        .expect("deny published")
        .expect("recv ok");
    match published {
        BusMessage::PermissionResponse { approved, .. } => assert!(!approved),
        _ => panic!("expected a permission response"),
    }
}
