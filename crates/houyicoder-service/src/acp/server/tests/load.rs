//! session/load: history replay before the reply, the modes and config the
//! reply carries, the no-resend guarantee on the next prompt, and the id
//! mismatch refusal.

use super::*;
use houyicoder_context::SessionLogEntry;
use houyicoder_core::agent::Runner;
use houyicoder_protocol::acp_wire::LoadSessionResponse;

use crate::acp::adapter::{SessionFacts, SessionView, session_config_options, session_modes};

/// Build a runner over a caller-supplied store so the test can seed durable
/// history the same store serves to the replay.
fn runner_over(store: Arc<SessionStore>) -> Arc<Runner> {
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("second answer"));
    Arc::new(Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    ))
}

fn record(session: SessionId, event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event,
    }
}

async fn append_history(store: &SessionStore, session: SessionId) {
    for event in [
        SessionEvent::UserInput {
            text: "first question".into(),
        },
        SessionEvent::Reasoning {
            text: "thinking".into(),
        },
        SessionEvent::AssistantMessage {
            text: "first answer".into(),
            thinking: None,
        },
        SessionEvent::ToolCall {
            call_id: "call_1".into(),
            tool: "bash".into(),
            input: json!({ "command": "echo hi" }),
        },
        SessionEvent::ToolResult {
            call_id: "call_1".into(),
            output: json!({ "stdout": "hi" }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        },
    ] {
        store.append(record(session, event)).await.expect("append");
    }
}

/// Spawn a server over the given runner, with the facts closure wired so the
/// load reply carries modes and config options.
fn spawn_load_server(
    runner: Arc<Runner>,
    session: SessionId,
) -> (
    JoinHandle<Result<(), ProtocolError>>,
    mpsc::Sender<String>,
    mpsc::Receiver<String>,
) {
    let gate = Arc::new(DefaultModeGate::new());
    let facts_gate = gate.clone();
    let facts_runner = Arc::clone(&runner);
    let facts_models: Vec<String> = Vec::new();
    let facts: SessionFacts = Arc::new(move || SessionView {
        modes: session_modes(facts_gate.as_ref()),
        config_options: session_config_options(facts_runner.as_ref(), &facts_models),
    });
    let adapter = Arc::new(
        AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
            .with_session_facts(facts),
    );
    let srv = AcpServer::new(adapter, runner, gate, session);
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, client_rx) = mpsc::channel::<String>(256);
    let io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { srv.serve(io).await });
    (handle, client_tx, client_rx)
}

/// Read frames until the reply for the given id arrives, collecting the
/// sessionUpdate kinds seen before it, in order.
async fn recv_updates_then_reply(rx: &mut mpsc::Receiver<String>, id: i64) -> (Vec<String>, Value) {
    let mut kinds = Vec::new();
    loop {
        let frame = recv(rx).await;
        let Ok(msg) = serde_json::from_str::<Value>(&frame) else {
            continue;
        };
        if msg.get("method") == Some(&json!("session/update")) {
            let kind = msg["params"]["update"]["sessionUpdate"]
                .as_str()
                .unwrap_or_default();
            kinds.push(kind.to_string());
            continue;
        }
        if msg.get("id") == Some(&json!(id)) {
            return (kinds, msg);
        }
    }
}

/// Loading a session replays its whole durable history as session/update
/// notifications in append order, then replies with the modes and config the
/// live gate and runner offer. The replayed kinds are exactly the mapped
/// durable events, with the user and agent chunks present.
#[tokio::test]
async fn test_load_replays_before_reply() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    append_history(&store, session).await;
    let runner = runner_over(Arc::clone(&store));
    let (handle, tx, mut rx) = spawn_load_server(runner, session);

    let params = json!({ "sessionId": session.to_string(), "cwd": "/tmp" });
    send(&tx, &AcpRequest::new(1, "session/load", params)).await;
    let (kinds, reply) = recv_updates_then_reply(&mut rx, 1).await;
    assert_eq!(
        kinds,
        vec![
            "user_message_chunk",
            "agent_thought_chunk",
            "agent_message_chunk",
            "tool_call",
            "tool_call_update",
        ],
        "history replays in append order before the reply"
    );
    let result = reply.get("result").cloned().expect("load reply result");
    let typed: LoadSessionResponse = serde_json::from_value(result).expect("typed load response");
    assert!(typed.modes.is_some(), "reply carries modes");
    assert!(
        typed.config_options.as_ref().is_some_and(|v| !v.is_empty()),
        "reply carries config options"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A prompt after the replay does not resend the replayed history: the
/// pushed cursor advanced past it, so only the new turn's records go out.
#[tokio::test]
async fn test_load_does_not_resend() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    append_history(&store, session).await;
    let runner = runner_over(Arc::clone(&store));
    let (handle, tx, mut rx) = spawn_load_server(runner, session);

    let params = json!({ "sessionId": session.to_string(), "cwd": "/tmp" });
    send(&tx, &AcpRequest::new(1, "session/load", params)).await;
    drop(recv_updates_then_reply(&mut rx, 1).await);

    send(&tx, &prompt_request(session, 2)).await;
    let mut after_load = Vec::new();
    loop {
        let frame = recv(&mut rx).await;
        let Ok(msg) = serde_json::from_str::<Value>(&frame) else {
            continue;
        };
        if msg.get("method") == Some(&json!("session/update")) {
            let text = msg["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            after_load.push(text);
            continue;
        }
        if msg.get("id") == Some(&json!(2)) {
            break;
        }
    }
    assert!(
        !after_load.iter().any(|t| t == "first question"),
        "the replayed user message is not resent: {after_load:?}"
    );
    assert!(
        !after_load.iter().any(|t| t == "first answer"),
        "the replayed agent message is not resent: {after_load:?}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A load naming a different session is refused with InvalidParams that says
/// which session this connection serves.
#[tokio::test]
async fn test_load_id_mismatch_refused() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = runner_over(store);
    let (handle, tx, mut rx) = spawn_load_server(runner, session);

    let other = SessionId::new();
    let params = json!({ "sessionId": other.to_string(), "cwd": "/tmp" });
    send(&tx, &AcpRequest::new(1, "session/load", params)).await;
    let error = recv_acp_error(&mut rx).await;
    assert_eq!(error.code, AcpErrorCode::InvalidParams);
    assert!(
        error.message.contains("serves session"),
        "the refusal names the served session: {}",
        error.message
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A tool call with no matching result (a turn cut off mid-call) is closed as
/// failed at the end of the replay, so the client stops waiting on a call that
/// will never finish. Events that map to no session/update are skipped without
/// breaking the replay.
#[tokio::test]
async fn test_load_closes_open_call() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let history = [
        SessionEvent::UserInput { text: "ask".into() },
        // Maps to no session/update, so the replay skips it.
        SessionEvent::Unknown,
        // An orphan call: no ToolResult follows it.
        SessionEvent::ToolCall {
            call_id: "orphan".into(),
            tool: "bash".into(),
            input: json!({ "command": "sleep" }),
        },
    ];
    for event in history {
        store.append(record(session, event)).await.expect("append");
    }
    let runner = runner_over(Arc::clone(&store));
    let (handle, tx, mut rx) = spawn_load_server(runner, session);

    let params = json!({ "sessionId": session.to_string(), "cwd": "/tmp" });
    send(&tx, &AcpRequest::new(1, "session/load", params)).await;
    let mut updates = Vec::new();
    loop {
        let frame = recv(&mut rx).await;
        let Ok(msg) = serde_json::from_str::<Value>(&frame) else {
            continue;
        };
        if msg.get("method") == Some(&json!("session/update")) {
            updates.push(msg["params"]["update"].clone());
            continue;
        }
        if msg.get("id") == Some(&json!(1)) {
            break;
        }
    }
    let kinds: Vec<&str> = updates
        .iter()
        .map(|u| u["sessionUpdate"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        kinds,
        vec!["user_message_chunk", "tool_call", "tool_call_update"],
        "the orphan call is closed as failed after its tool_call"
    );
    let failed = updates.last().expect("a closing update");
    assert_eq!(
        failed["toolCallId"].as_str(),
        Some("orphan"),
        "the failed update names the orphan call: {failed}"
    );
    assert_eq!(
        failed["status"].as_str(),
        Some("failed"),
        "the orphan call is closed as failed: {failed}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A tool result too large to encode degrades to a completion update without
/// its raw output, so the call still ends rather than its card spinning
/// forever, and the records after it still replay.
#[tokio::test]
async fn test_load_replaces_oversized() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    // A tool result larger than the per-message bound cannot encode.
    let huge = "x".repeat(9 * 1024 * 1024);
    for event in [
        SessionEvent::ToolCall {
            call_id: "big".into(),
            tool: "bash".into(),
            input: json!({ "command": "cat huge" }),
        },
        SessionEvent::ToolResult {
            call_id: "big".into(),
            output: json!({ "stdout": huge.clone() }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        },
        // A plain message larger than the bound exercises the text-degrade
        // path (a record with no tool identity), distinct from the tool
        // completion path above.
        SessionEvent::AssistantMessage {
            text: huge,
            thinking: None,
        },
        SessionEvent::AssistantMessage {
            text: "after the big one".into(),
            thinking: None,
        },
    ] {
        store.append(record(session, event)).await.expect("append");
    }
    let runner = runner_over(Arc::clone(&store));
    let (handle, tx, mut rx) = spawn_load_server(runner, session);

    let params = json!({ "sessionId": session.to_string(), "cwd": "/tmp" });
    send(&tx, &AcpRequest::new(1, "session/load", params)).await;
    let mut updates = Vec::new();
    loop {
        let frame = recv(&mut rx).await;
        let Ok(msg) = serde_json::from_str::<Value>(&frame) else {
            continue;
        };
        if msg.get("method") == Some(&json!("session/update")) {
            updates.push(msg["params"]["update"].clone());
            continue;
        }
        if msg.get("id") == Some(&json!(1)) {
            break;
        }
    }
    let completion = updates
        .iter()
        .find(|u| {
            u["sessionUpdate"] == json!("tool_call_update") && u["toolCallId"] == json!("big")
        })
        .expect("the oversized result still completes its call");
    assert_eq!(
        completion["status"].as_str(),
        Some("completed"),
        "the call completes rather than staying open: {completion}"
    );
    assert!(
        completion["rawOutput"].is_null(),
        "the oversized output is dropped: {completion}"
    );
    assert!(
        updates.iter().any(|u| u["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("after the big one"))),
        "the record after the oversized one still replays"
    );
    assert!(
        updates.iter().any(|u| u["content"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("too large to replay"))),
        "the oversized message degrades to a short notice"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A load with no params is refused with InvalidParams.
#[tokio::test]
async fn test_load_missing_params() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = runner_over(store);
    let (handle, tx, mut rx) = spawn_load_server(runner, session);

    let mut req = AcpRequest::new(1, "session/load", json!({}));
    req.params = None;
    send(&tx, &req).await;
    let error = recv_acp_error(&mut rx).await;
    assert_eq!(error.code, AcpErrorCode::InvalidParams);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A load whose params do not decode is refused with InvalidParams.
#[tokio::test]
async fn test_load_bad_params() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = runner_over(store);
    let (handle, tx, mut rx) = spawn_load_server(runner, session);

    // sessionId must be a string; a number fails to decode.
    send(
        &tx,
        &AcpRequest::new(1, "session/load", json!({ "sessionId": 42 })),
    )
    .await;
    let error = recv_acp_error(&mut rx).await;
    assert_eq!(error.code, AcpErrorCode::InvalidParams);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}
