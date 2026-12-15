//! Child-addressed session updates: the direct frame path, the idle loop,
//! and a live turn.

use super::*;
use crate::acp::server::IdleEvent;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};

fn child_started(child: SessionId) -> BusMessage {
    BusMessage::ChildStarted {
        child: ChildDescriptor {
            agent_id: child.to_string(),
            agent_type: "explore".into(),
            description: "read the cache".into(),
            run_mode: ChildRunMode::Foreground,
            backend: None,
            parent_call: "call-1".into(),
        },
    }
}

fn child_text(child: SessionId, text: &str) -> BusMessage {
    BusMessage::ChildUpdate {
        child_id: child.to_string(),
        update: Box::new(SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text {
                text: text.to_string(),
            },
        ))),
    }
}

fn adapter() -> Arc<AcpAdapter> {
    Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ))
}

/// The direct frame path: an update sent under a child id carries that id,
/// and an id this process cannot address is dropped rather than misaddressed.
#[tokio::test]
async fn test_child_frame_addressed() {
    let session = SessionId::new();
    let child = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let mut server = AcpServer::new(adapter(), runner, Arc::new(DefaultModeGate::new()), session);
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    let update = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text {
        text: "hi".to_string(),
    }));
    server
        .push_update_to(&mut io, &child.to_string(), &update)
        .await
        .expect("push ok");
    let frame: Value = serde_json::from_str(&recv(&mut client_rx).await).expect("frame parses");
    assert_eq!(frame["method"], "session/update");
    assert_eq!(frame["params"]["sessionId"], json!(child.to_string()));
    server
        .push_update_to(&mut io, "not-a-session", &update)
        .await
        .expect("push ok");
    assert!(
        timeout(Duration::from_millis(50), client_rx.recv())
            .await
            .is_err(),
        "no frame is addressed to an unparseable id"
    );
    drop(client_tx);
}

/// A bus wired before the capability is declared still feeds the child
/// stream, so the two builder calls are order-free.
#[tokio::test]
async fn test_subagents_declared_after_bus() {
    let session = SessionId::new();
    let child = SessionId::new();
    let bus = Arc::new(AgentBus::new());
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let mut server = AcpServer::new(adapter(), runner, Arc::new(DefaultModeGate::new()), session)
        .with_bus(Some(bus.clone()))
        .with_client_subagents(true);
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    MessageBus::publish(bus.as_ref(), global_progress_topic(), child_started(child));
    let event = timeout(Duration::from_secs(1), server.next_idle())
        .await
        .expect("an idle event arrives");
    server.handle_idle(&mut io, event).await.expect("card sent");
    let frame: Value = serde_json::from_str(&recv(&mut client_rx).await).expect("frame parses");
    assert_eq!(frame["params"]["sessionId"], json!(session.to_string()));
    drop(client_tx);
}

/// Between prompts, a background child's own output is addressed to its
/// session, after the announcement that named the thread.
#[tokio::test]
async fn test_idle_forwards_child_stream() {
    let session = SessionId::new();
    let child = SessionId::new();
    let bus = Arc::new(AgentBus::new());
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let mut server = AcpServer::new(adapter(), runner, Arc::new(DefaultModeGate::new()), session)
        .with_client_subagents(true)
        .with_bus(Some(bus.clone()));
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    MessageBus::publish(bus.as_ref(), global_progress_topic(), child_started(child));
    let event = timeout(Duration::from_secs(1), server.next_idle())
        .await
        .expect("an idle event arrives");
    let IdleEvent::ChildCard(card) = event else {
        panic!("expected the announcement card");
    };
    server
        .handle_idle(&mut io, IdleEvent::ChildCard(card))
        .await
        .expect("card sent");
    let frame: Value = serde_json::from_str(&recv(&mut client_rx).await).expect("frame parses");
    assert_eq!(frame["params"]["sessionId"], json!(session.to_string()));
    MessageBus::publish(
        bus.as_ref(),
        global_child_update_topic(),
        child_text(child, "idle text"),
    );
    // The announcement also queues its card body, which precedes the child
    // stream, so drain card events until the child's own update surfaces.
    let mut target = String::new();
    let mut chunk = None;
    for _ in 0..4 {
        let event = timeout(Duration::from_secs(1), server.next_idle())
            .await
            .expect("an idle event arrives");
        match event {
            IdleEvent::ChildStream {
                session,
                update: child_update,
            } => {
                target = session;
                chunk = Some(child_update);
                break;
            }
            other => server.handle_idle(&mut io, other).await.expect("card sent"),
        }
    }
    let update = chunk.expect("the child stream surfaces");
    assert_eq!(target, child.to_string());
    server
        .handle_idle(
            &mut io,
            IdleEvent::ChildStream {
                session: target,
                update,
            },
        )
        .await
        .expect("stream sent");
    loop {
        let frame: Value = serde_json::from_str(&recv(&mut client_rx).await).expect("frame parses");
        if frame["params"]["sessionId"] == json!(child.to_string()) {
            break;
        }
    }
    drop(client_tx);
}

/// During a live turn, a running child's output reaches the client mid-turn,
/// addressed to the child session.
#[tokio::test]
async fn test_turn_forwards_child_stream() {
    let session = SessionId::new();
    let child = SessionId::new();
    let bus = Arc::new(AgentBus::new());
    let (runner, entered, release_tx) = blocking_runner();
    let server = AcpServer::new(adapter(), runner, Arc::new(DefaultModeGate::new()), session)
        .with_client_subagents(true)
        .with_bus(Some(bus.clone()));
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { server.serve(io).await });
    send(&client_tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    MessageBus::publish(bus.as_ref(), global_progress_topic(), child_started(child));
    MessageBus::publish(
        bus.as_ref(),
        global_child_update_topic(),
        child_text(child, "turn text"),
    );
    let mut seen_child = false;
    while !seen_child {
        let frame: Value = serde_json::from_str(&recv(&mut client_rx).await).expect("frame parses");
        if frame["params"]["sessionId"] == json!(child.to_string()) {
            seen_child = true;
        }
    }
    release_tx.send(()).expect("release the tool");
    drop(client_tx);
    handle.await.expect("join").expect("clean close");
}
