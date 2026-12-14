//! Tests for this module.

use super::*;
use crate::lifecycle::LifecycleState;
use futures::executor::block_on;
use houyicoder_api::provider::ModelProvider;
use houyicoder_core::agent::ToolRegistry;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_protocol::acp_wire::{AcpRequest, AcpRequestId, JsonRpcVersion};
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;

fn req(method: &str, id: i64) -> AcpRequest {
    AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(id),
        method: method.into(),
        params: None,
    }
}

#[test]
fn test_initialize_replies_acpx_caps() {
    let caps = AcpxCapabilities {
        streaming: true,
        cas: false,
        detach: true,
        ext_methods: vec!["_acpx/session/takeControl".into()],
    };
    let adapter = AcpAdapter::new(caps, 1, SessionLeaseStore::new());
    let resp = block_on(adapter.handle(&req("initialize", 5)));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(s.contains(r#""_meta":{"acpx""#), "{s}");
            assert!(s.contains(r#""loadSession":true"#), "{s}");
            assert!(
                s.contains(r#""extMethods":["_acpx/session/takeControl"]"#),
                "{s}"
            );
        }
        AcpResponse::Error { .. } => panic!("initialize must succeed"),
    }
}

#[test]
fn test_initialize_advertises_agent_info() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let resp = block_on(adapter.handle(&req("initialize", 5)));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(s.contains(r#""agentInfo":{"name":"houyi""#), "{s}");
        }
        AcpResponse::Error { .. } => panic!("initialize must succeed"),
    }
}

#[test]
fn test_initialize_auth_with_terminal() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let mut request = req("initialize", 5);
    request.params = Some(serde_json::json!({
        "protocolVersion": 1,
        "clientCapabilities": { "terminal": true }
    }));
    let resp = block_on(adapter.handle(&request));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(s.contains(r#""authMethods":[{"id":"provider-key""#), "{s}");
        }
        AcpResponse::Error { .. } => panic!("initialize must succeed"),
    }
}

#[test]
fn test_initialize_auth_omitted() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let mut request = req("initialize", 5);
    request.params = Some(serde_json::json!({
        "protocolVersion": 1,
        "clientCapabilities": { "terminal": false }
    }));
    let resp = block_on(adapter.handle(&request));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(
                !s.contains("provider-key"),
                "no terminal, no auth method: {s}"
            );
        }
        AcpResponse::Error { .. } => panic!("initialize must succeed"),
    }
}

#[test]
fn test_load_capability_enabled() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
        .with_load_session(true);
    let resp = block_on(adapter.handle(&req("initialize", 5)));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(s.contains(r#""loadSession":true"#), "{s}");
        }
        AcpResponse::Error { .. } => panic!("initialize must succeed"),
    }
}

#[test]
fn test_load_capability_disabled() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let resp = block_on(adapter.handle(&req("initialize", 5)));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(s.contains(r#""loadSession":false"#), "{s}");
        }
        AcpResponse::Error { .. } => panic!("initialize must succeed"),
    }
}

#[test]
fn test_unknown_method_not_found() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let resp = block_on(adapter.handle(&req("bogus", 9)));
    match resp {
        AcpResponse::Error { error, id, .. } => {
            assert!(matches!(id, AcpRequestId::Number(9)));
            assert_eq!(error.code, AcpErrorCode::MethodNotFound);
        }
        AcpResponse::Result { .. } => panic!("unknown method must error"),
    }
}

use std::sync::Arc;
use std::sync::Mutex;

use houyicoder_protocol::acp_wire::McpServer;
use houyicoder_protocol::acp_wire::NewSessionRequest;

/// A bound adapter answers session/new with the runner's own session id and
/// hands the request's workspace facts to the binding, so a stock client
/// that prompts against the returned id drives the session the runner
/// actually runs. The binding records what it saw; the assertions read the
/// recorded request rather than the id alone, so a regression that answers
/// the right id without applying the workspace still fails here.
#[test]
fn test_acp_new_session_binds() {
    let bound_session = SessionId::new();
    let seen: Arc<Mutex<Option<NewSessionRequest>>> = Arc::new(Mutex::new(None));
    let record = Arc::clone(&seen);
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
        .with_session_binding(Arc::new(move |params: &NewSessionRequest| {
            *record.lock().expect("seen lock") = Some(params.clone());
            bound_session
        }));
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(9),
        method: "session/new".into(),
        params: Some(serde_json::json!({
            "cwd": "/work/acp",
            "additionalDirectories": ["/work/libs"],
            "mcpServers": [
                {"name": "fs", "command": "/usr/bin/fsmcp", "args": ["--stdio"]},
                {"type": "http", "name": "web", "url": "https://acp.example/mcp"}
            ]
        })),
    };
    let resp = block_on(adapter.handle(&req));
    let result = match resp {
        AcpResponse::Result { result, .. } => result,
        AcpResponse::Error { .. } => panic!("bound new_session must succeed"),
    };
    assert_eq!(
        result.get("sessionId").and_then(|v| v.as_str()),
        Some(bound_session.to_string().as_str()),
        "the reply carries the bound runner session id"
    );
    let seen = seen
        .lock()
        .expect("seen lock")
        .clone()
        .expect("binding ran");
    assert_eq!(seen.cwd, "/work/acp");
    assert_eq!(seen.additional_directories, vec!["/work/libs".to_string()]);
    // The stdio entry decodes without a type tag; the http entry keeps its
    // explicit one. Both shapes arrive typed, not as opaque JSON.
    match seen.mcp_servers.as_slice() {
        [McpServer::Stdio(stdio), McpServer::Http(http)] => {
            assert_eq!(stdio.command, "/usr/bin/fsmcp");
            assert_eq!(stdio.args, vec!["--stdio".to_string()]);
            assert_eq!(http.url, "https://acp.example/mcp");
        }
        other => panic!("mcp servers decoded wrong: {other:?}"),
    }
}

#[test]
fn test_load_session_reattaches_known() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: None,
        runner_checkpoint: Vec::new(),
        lease_holder: None,
        cancelled: false,
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, store);
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(3),
        method: "session/load".into(),
        params: Some(serde_json::json!({"sessionId": sid.to_string(), "cwd": "/tmp"})),
    };
    let resp = block_on(adapter.handle(&req));
    assert!(
        matches!(resp, AcpResponse::Result { .. }),
        "load must succeed"
    );
}

#[test]
fn test_load_session_unknown_fails() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    // A real ULID-shaped id that no session is registered under.
    let sid = SessionId::new().to_string();
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(4),
        method: "session/load".into(),
        params: Some(serde_json::json!({"sessionId": sid, "cwd": "/tmp"})),
    };
    let resp = block_on(adapter.handle(&req));
    match resp {
        AcpResponse::Error { error, .. } => {
            assert_eq!(error.code, AcpErrorCode::ResourceNotFound);
        }
        AcpResponse::Result { .. } => panic!("unknown session must error"),
    }
}

#[test]
fn test_take_control_grants_lease() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: None,
        runner_checkpoint: Vec::new(),
        lease_holder: None,
        cancelled: false,
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, store);
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(7),
        method: "_acpx/session/takeControl".into(),
        params: Some(serde_json::json!({"sessionId": sid.to_string()})),
    };
    let resp = block_on(adapter.handle(&req));
    match resp {
        AcpResponse::Result { result, .. } => {
            assert!(
                result.to_string().contains(r#""type":"granted""#),
                "{result}"
            );
        }
        AcpResponse::Error { .. } => panic!("takeControl must succeed"),
    }
}

/// A parked PendingTurn is detected on takeControl: the adapter reports
/// pending_resent: true so the new lease holder knows a pending permission
/// ask exists to re-emit. This exercises the detection mechanism at the
/// adapter boundary; the actual re-send over a persistent transport is the
/// activation step (lands when an ACP client reaches this adapter over a
/// persistent local transport).
#[test]
fn test_take_control_reports_pending() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: Some(PendingTurn {
            remaining: vec![PendingPermission {
                call_id: "toolu_1".into(),
                tool: "bash".into(),
                input: serde_json::json!({}),
                reason: None,
            }],
            decided: Vec::new(),
        }),
        runner_checkpoint: Vec::new(),
        lease_holder: None,
        cancelled: false,
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, store);
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(8),
        method: "_acpx/session/takeControl".into(),
        params: Some(serde_json::json!({"sessionId": sid.to_string()})),
    };
    let resp = block_on(adapter.handle(&req));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(s.contains(r#""type":"granted""#), "{s}");
            assert!(
                s.contains(r#""pending_resent":true"#),
                "must report pending when a PendingTurn is parked: {s}"
            );
        }
        AcpResponse::Error { .. } => panic!("takeControl must succeed"),
    }
}

/// No parked PendingTurn: pending_resent is absent (None), so the new
/// holder is not told to expect a re-emit. The complement of the positive
/// test above, covering the no-pending path.
#[test]
fn test_take_control_no_pending() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: None,
        runner_checkpoint: Vec::new(),
        lease_holder: None,
        cancelled: false,
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, store);
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(9),
        method: "_acpx/session/takeControl".into(),
        params: Some(serde_json::json!({"sessionId": sid.to_string()})),
    };
    let resp = block_on(adapter.handle(&req));
    match resp {
        AcpResponse::Result { result, .. } => {
            let s = result.to_string();
            assert!(s.contains(r#""type":"granted""#), "{s}");
            assert!(
                !s.contains(r#""pending_resent":true"#),
                "no pending must not report pending_resent true: {s}"
            );
        }
        AcpResponse::Error { .. } => panic!("takeControl must succeed"),
    }
}

#[test]
fn test_take_control_denied_lease() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: None,
        runner_checkpoint: Vec::new(),
        lease_holder: Some("someone".into()),
        cancelled: false,
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, store);
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(8),
        method: "_acpx/session/takeControl".into(),
        params: Some(serde_json::json!({"sessionId": sid.to_string()})),
    };
    let resp = block_on(adapter.handle(&req));
    match resp {
        AcpResponse::Result { result, .. } => {
            assert!(
                result.to_string().contains(r#""type":"denied""#),
                "{result}"
            );
        }
        AcpResponse::Error { .. } => panic!("held lease must deny, not error"),
    }
}

#[test]
fn test_cancel_notification_reaps_session() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: None,
        runner_checkpoint: Vec::new(),
        lease_holder: Some("x".into()),
        cancelled: false,
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, store.clone());
    let notif = AcpNotification::new(
        "session/cancel",
        serde_json::json!({"sessionId": sid.to_string()}),
    );
    block_on(adapter.handle_notification(&notif));
    assert_eq!(store.state(sid), LifecycleState::Cancelled);
}

/// model_options returns the settings catalog plus the runner's active
/// model, so a resumed session whose model is not in the catalog still has
/// a row.
#[test]
fn test_model_options_includes_active() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
        RunnerConfig {
            model: "active-model".into(),
            ..RunnerConfig::default()
        },
    );
    let options = model_options(&runner);
    assert!(
        options.iter().any(|m| m == "active-model"),
        "the active model is included: {options:?}"
    );
}

/// A session/new reply carries the modes and config options the composition
/// root supplied through the facts closure, so a stock client learns what it
/// may switch at the same time it learns the session id.
#[test]
fn test_new_session_reports_view() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
        RunnerConfig {
            model: "m1".into(),
            ..RunnerConfig::default()
        },
    );
    let gate = Arc::new(DefaultModeGate::new());
    let facts_runner = Arc::new(runner);
    let facts_gate = gate.clone();
    let facts_models: Vec<String> = Vec::new();
    let facts: SessionFacts = Arc::new(move || SessionView {
        modes: session_modes(facts_gate.as_ref()),
        config_options: session_config_options(facts_runner.as_ref(), &facts_models),
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
        .with_session_facts(facts);
    let params = serde_json::json!({"cwd": "/x", "mcpServers": []});
    let resp = block_on(adapter.handle(&AcpRequest::new(1, "session/new", params)));
    let s = match resp {
        AcpResponse::Result { result, .. } => result.to_string(),
        _ => panic!("expected a result, got {resp:?}"),
    };
    assert!(s.contains(r#""currentModeId":"auto""#), "{s}");
    assert!(s.contains(r#""configOptions""#), "{s}");
    assert!(s.contains(r#""id":"model""#), "{s}");
    assert!(s.contains(r#""currentValue":"m1""#), "{s}");
    // The thought-depth option is in the same list, so a client can switch
    // effort from session/new onward rather than only after a load.
    assert!(s.contains(r#""id":"thought_level""#), "{s}");
}

/// A load of a known session answers with the modes and config options the
/// facts closure reports, the same view session/new sends, so a reattaching
/// client learns what it may switch from the load reply.
#[test]
fn test_load_reports_view() {
    let store = SessionLeaseStore::new();
    let sid = SessionId::new();
    store.insert(SessionRecord {
        session_id: sid,
        event_cursor: EventId::new(),
        pending: None,
        runner_checkpoint: Vec::new(),
        lease_holder: None,
        cancelled: false,
    });
    let facts: SessionFacts = Arc::new(|| SessionView {
        modes: SessionModeState {
            current_mode_id: "manual".into(),
            available_modes: Vec::new(),
            meta: None,
        },
        config_options: vec![SessionConfigOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: None,
            kind: SessionConfigKind::Select {
                current_value: "m1".into(),
                options: Vec::new(),
            },
            meta: None,
        }],
    });
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, store).with_session_facts(facts);
    let req = AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(6),
        method: "session/load".into(),
        params: Some(serde_json::json!({"sessionId": sid.to_string(), "cwd": "/tmp"})),
    };
    let resp = block_on(adapter.handle(&req));
    let result = match resp {
        AcpResponse::Result { result, .. } => result,
        AcpResponse::Error { .. } => panic!("load must succeed"),
    };
    let s = result.to_string();
    assert!(s.contains(r#""currentModeId":"manual""#), "{s}");
    assert!(s.contains(r#""id":"model""#), "{s}");
}
