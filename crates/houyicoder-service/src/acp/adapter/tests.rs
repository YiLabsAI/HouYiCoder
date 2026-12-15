//! Tests for this module.

use super::*;
use crate::lifecycle::LifecycleState;
use futures::executor::block_on;
use houyicoder_api::provider::ModelProvider;
use houyicoder_context::PromptRecord;
use houyicoder_core::agent::ToolRegistry;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_protocol::acp_wire::{AcpRequest, AcpRequestId, JsonRpcVersion};
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
#[cfg(unix)]
use std::os::unix::fs::symlink;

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
fn test_initialize_advertises_sessions() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let resp = block_on(adapter.handle(&req("initialize", 5)));
    match resp {
        AcpResponse::Result { result, .. } => {
            let session = &result["agentCapabilities"]["sessionCapabilities"];
            for method in ["list", "delete", "close", "resume", "fork"] {
                assert!(
                    session.get(method).is_some(),
                    "sessionCapabilities must advertise {method}: {session}"
                );
            }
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
fn test_initialize_prompt_capabilities() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let resp = block_on(adapter.handle(&req("initialize", 5)));
    match resp {
        AcpResponse::Result { result, .. } => {
            let caps = &result["agentCapabilities"]["promptCapabilities"];
            assert_eq!(caps["embeddedContext"], true, "{caps}");
            assert_eq!(caps["image"], false, "{caps}");
            assert_eq!(caps["audio"], false, "{caps}");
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

// Session administration: list, delete, retitle, and the auth handshake act on
// a descriptor store and a sessions root the catalog supplies.

use crate::lifecycle::SessionLeaseStore;
use houyicoder_context::session_class::{LOCK_FILE, LOG_FILE, create_lock_file, session_dir};
use houyicoder_context::{
    NameSource, SessionDescriptor, SessionDescriptorStore, SessionProvenance,
};
use houyicoder_memory::FileDescriptorStore;
use houyicoder_protocol::acp_wire::ListSessionsResponse;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};

/// A fresh directory under the process temp dir, unique per call so parallel
/// tests never share a store.
fn unique_root(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut path = env::temp_dir();
    path.push(format!(
        "hc-sessadmin-{tag}-{}-{}",
        process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    path
}

/// A user-session descriptor, the provenance that classifies as the user's own
/// rather than a spawned child.
fn user_descriptor(cwd: &str, name: Option<&str>) -> SessionDescriptor {
    SessionDescriptor {
        name: name.map(str::to_string),
        name_source: if name.is_some() {
            NameSource::User
        } else {
            NameSource::Auto
        },
        cwd: cwd.to_string(),
        model: "test-model".to_string(),
        provenance: SessionProvenance::Fresh,
        version: "0.0.0".to_string(),
        created_at: 1,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        prompt_coverage: Default::default(),
    }
}

/// Write one stored session: its descriptor plus the log that makes the store
/// classify it as the user's own.
fn write_session(root: &Path, sid: SessionId, cwd: &str, name: Option<&str>) {
    let store = FileDescriptorStore::new(root.to_path_buf());
    store
        .write_descriptor(sid, &user_descriptor(cwd, name))
        .expect("write descriptor");
    let dir = session_dir(root, sid);
    fs::write(dir.join(LOG_FILE), b"").expect("write log");
}

fn catalog_adapter(root: &Path) -> AcpAdapter {
    let catalog = Arc::new(SessionCatalog::from_root(root.to_path_buf()));
    AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new()).with_catalog(catalog)
}

fn request(method: &str, id: i64, params: serde_json::Value) -> AcpRequest {
    AcpRequest {
        jsonrpc: JsonRpcVersion::V2,
        id: AcpRequestId::Number(id),
        method: method.into(),
        params: Some(params),
    }
}

fn ok_result(resp: AcpResponse) -> serde_json::Value {
    match resp {
        AcpResponse::Result { result, .. } => result,
        AcpResponse::Error { error, .. } => panic!("expected ok, got error: {error:?}"),
    }
}

#[test]
fn test_list_filters_by_workspace() {
    let root = unique_root("list");
    let a1 = SessionId::new();
    let a2 = SessionId::new();
    let b1 = SessionId::new();
    write_session(&root, a1, "/ws/a", Some("Alpha"));
    write_session(&root, a2, "/ws/a", None);
    write_session(&root, b1, "/ws/b", None);
    let adapter = catalog_adapter(&root);

    let resp = block_on(adapter.handle(&request(
        "session/list",
        1,
        serde_json::json!({ "cwd": "/ws/a" }),
    )));
    let parsed: ListSessionsResponse =
        serde_json::from_value(ok_result(resp)).expect("decode list response");
    assert_eq!(parsed.sessions.len(), 2, "only the workspace's sessions");
    assert!(parsed.sessions.iter().all(|s| s.cwd == "/ws/a"));
    assert!(
        parsed
            .sessions
            .iter()
            .any(|s| s.title.as_deref() == Some("Alpha")),
        "a titled session keeps its title"
    );
    assert!(
        parsed.next_cursor.is_none(),
        "a short page exhausts the store"
    );
}

#[test]
fn test_delete_removes_session_dir() {
    let root = unique_root("delete");
    let sid = SessionId::new();
    write_session(&root, sid, "/ws/a", None);
    let dir = session_dir(&root, sid);
    assert!(dir.is_dir());
    let adapter = catalog_adapter(&root);

    let resp = block_on(adapter.handle(&request(
        "session/delete",
        1,
        serde_json::json!({ "sessionId": sid.to_string() }),
    )));
    ok_result(resp);
    assert!(!dir.exists(), "the session directory is gone");
    let store = FileDescriptorStore::new(root.to_path_buf());
    assert!(
        store.read_descriptor(sid).is_none(),
        "the descriptor is gone"
    );
}

#[test]
fn test_delete_missing_dir_clears() {
    let root = unique_root("delete-empty");
    let sid = SessionId::new();
    write_session(&root, sid, "/ws/a", None);
    let dir = session_dir(&root, sid);
    fs::remove_dir_all(&dir).expect("remove session dir");
    let adapter = catalog_adapter(&root);

    let resp = block_on(adapter.handle(&request(
        "session/delete",
        1,
        serde_json::json!({ "sessionId": sid.to_string() }),
    )));
    ok_result(resp);
    let store = FileDescriptorStore::new(root.to_path_buf());
    assert!(
        store.read_descriptor(sid).is_none(),
        "the descriptor is gone"
    );
}

#[test]
fn test_set_title_marks_user() {
    let root = unique_root("title");
    let sid = SessionId::new();
    write_session(&root, sid, "/ws/a", None);
    let adapter = catalog_adapter(&root);

    let resp = block_on(adapter.handle(&request(
        "session/set_title",
        1,
        serde_json::json!({ "sessionId": sid.to_string(), "title": "  Renamed  " }),
    )));
    ok_result(resp);
    let store = FileDescriptorStore::new(root.to_path_buf());
    let descriptor = store.read_descriptor(sid).expect("descriptor present");
    assert_eq!(
        descriptor.name.as_deref(),
        Some("Renamed"),
        "title is trimmed"
    );
    assert_eq!(descriptor.name_source, NameSource::User);

    // An empty title clears back to the derived name.
    let resp = block_on(adapter.handle(&request(
        "session/set_title",
        2,
        serde_json::json!({ "sessionId": sid.to_string(), "title": "" }),
    )));
    ok_result(resp);
    let descriptor = store.read_descriptor(sid).expect("descriptor present");
    assert!(descriptor.name.is_none(), "empty clears the name");
    assert_eq!(descriptor.name_source, NameSource::Auto);
}

#[test]
fn test_authenticate_rejects_unknown_method() {
    let root = unique_root("auth");
    let adapter = catalog_adapter(&root);

    let resp = block_on(adapter.handle(&request(
        "authenticate",
        1,
        serde_json::json!({ "methodId": "provider-key" }),
    )));
    ok_result(resp);

    let resp = block_on(adapter.handle(&request(
        "authenticate",
        2,
        serde_json::json!({ "methodId": "nope" }),
    )));
    assert!(
        matches!(resp, AcpResponse::Error { .. }),
        "an unknown method is rejected"
    );
}

#[test]
fn test_logout_succeeds() {
    let root = unique_root("logout");
    let adapter = catalog_adapter(&root);
    let resp = block_on(adapter.handle(&request("logout", 1, serde_json::json!({}))));
    ok_result(resp);
}

#[test]
fn test_list_without_catalog_errors() {
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new());
    let resp = block_on(adapter.handle(&request("session/list", 1, serde_json::json!({}))));
    assert!(
        matches!(resp, AcpResponse::Error { .. }),
        "no catalog means no store wired"
    );
}

fn err_code(resp: AcpResponse) -> AcpErrorCode {
    match resp {
        AcpResponse::Error { error, .. } => error.code,
        AcpResponse::Result { .. } => panic!("expected error, got a result"),
    }
}

#[test]
fn test_list_rejects_bad_cursor() {
    let root = unique_root("badcursor");
    write_session(&root, SessionId::new(), "/ws/a", None);
    let adapter = catalog_adapter(&root);
    let resp = block_on(adapter.handle(&request(
        "session/list",
        1,
        serde_json::json!({ "cursor": "not-a-cursor" }),
    )));
    assert_eq!(err_code(resp), AcpErrorCode::InvalidParams);
}

#[test]
fn test_list_returns_all_cwds() {
    let root = unique_root("allcwd");
    write_session(&root, SessionId::new(), "/ws/a", None);
    write_session(&root, SessionId::new(), "/ws/b", None);
    let adapter = catalog_adapter(&root);
    let resp = block_on(adapter.handle(&request("session/list", 1, serde_json::json!({}))));
    let result = ok_result(resp);
    let sessions = result["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 2, "no cwd filter lists every workspace");
}

#[test]
fn test_list_pages_past_limit() {
    let root = unique_root("paging");
    for _ in 0..50 {
        write_session(&root, SessionId::new(), "/ws/p", None);
    }
    let adapter = catalog_adapter(&root);
    let first = ok_result(block_on(adapter.handle(&request(
        "session/list",
        1,
        serde_json::json!({}),
    ))));
    assert_eq!(first["sessions"].as_array().unwrap().len(), 50);
    let cursor = first["nextCursor"]
        .as_str()
        .expect("full page yields cursor");
    let second = ok_result(block_on(adapter.handle(&request(
        "session/list",
        2,
        serde_json::json!({ "cursor": cursor }),
    ))));
    assert!(
        second["nextCursor"].is_null(),
        "the page below the cursor is empty"
    );
}

#[test]
fn test_delete_rejects_bad_id() {
    let root = unique_root("baddel");
    let adapter = catalog_adapter(&root);
    let resp = block_on(adapter.handle(&request(
        "session/delete",
        1,
        serde_json::json!({ "sessionId": "not-a-session-id" }),
    )));
    assert_eq!(err_code(resp), AcpErrorCode::InvalidParams);
}

#[test]
fn test_retitle_rejects_bad_id() {
    let root = unique_root("badtit");
    let adapter = catalog_adapter(&root);
    let resp = block_on(adapter.handle(&request(
        "session/set_title",
        1,
        serde_json::json!({ "sessionId": "not-a-session-id", "title": "x" }),
    )));
    assert_eq!(err_code(resp), AcpErrorCode::InvalidParams);
}

#[test]
fn test_retitle_unknown_errors() {
    let root = unique_root("nosit");
    let adapter = catalog_adapter(&root);
    let resp = block_on(adapter.handle(&request(
        "session/set_title",
        1,
        serde_json::json!({ "sessionId": SessionId::new().to_string(), "title": "x" }),
    )));
    assert_eq!(err_code(resp), AcpErrorCode::ResourceNotFound);
}

#[test]
fn test_bad_params_rejected() {
    let root = unique_root("badparams");
    let adapter = catalog_adapter(&root);
    let cases = [
        ("session/list", serde_json::json!({ "cwd": 123 })),
        ("session/delete", serde_json::json!({ "sessionId": 123 })),
        (
            "session/set_title",
            serde_json::json!({ "sessionId": 123, "title": "x" }),
        ),
        ("authenticate", serde_json::json!({ "methodId": 123 })),
        ("logout", serde_json::json!({ "_meta": 123 })),
    ];
    for (method, params) in cases {
        let resp = block_on(adapter.handle(&request(method, 1, params)));
        assert_eq!(
            err_code(resp),
            AcpErrorCode::InvalidParams,
            "{method} with undecodable params"
        );
    }
}

fn write_prompted(root: &Path, sid: SessionId) {
    let mut descriptor = user_descriptor("/ws/a", None);
    descriptor.first_prompt = Some(PromptRecord {
        text: "ship it".into(),
        event_id: EventId::new(),
    });
    let store = FileDescriptorStore::new(root.to_path_buf());
    store
        .write_descriptor(sid, &descriptor)
        .expect("write descriptor");
    fs::write(session_dir(root, sid).join(LOG_FILE), b"").expect("write log");
}

#[test]
fn test_reclaim_unprompted_removes() {
    let root = unique_root("reclaim");
    let sid = SessionId::new();
    let dir = session_dir(&root, sid);
    fs::create_dir_all(&dir).expect("session dir");
    fs::write(dir.join(LOCK_FILE), b"").expect("lock file");
    let catalog = SessionCatalog::from_root(root.clone());
    catalog.reclaim_if_unprompted(sid);
    assert!(!dir.exists(), "an unused session leaves nothing behind");
}

/// An empty session another process is opening is left alone: reclaim takes
/// the same disk lock a delete does, so it never removes a directory a writer
/// has just begun to fill.
#[test]
fn test_reclaim_skips_held_lock() {
    let root = unique_root("reclaim-held");
    let sid = SessionId::new();
    let dir = session_dir(&root, sid);
    fs::create_dir_all(&dir).expect("session dir");
    let held = create_lock_file(&dir.join(LOCK_FILE)).expect("lock file");
    held.try_lock().expect("hold the lock");
    let catalog = SessionCatalog::from_root(root.clone());

    catalog.reclaim_if_unprompted(sid);
    assert!(
        dir.exists(),
        "a held empty session is left to the process holding it"
    );

    drop(held);
    catalog.reclaim_if_unprompted(sid);
    assert!(
        !dir.exists(),
        "the empty session is removed once it is free"
    );
}

/// A greeting opens no task statement, so the descriptor records no prompt,
/// yet the conversation is on disk. Closing it must keep the history.
#[test]
fn test_reclaim_logged_keeps() {
    let root = unique_root("keep-log");
    let sid = SessionId::new();
    write_session(&root, sid, "/ws/a", None);
    let catalog = SessionCatalog::from_root(root.clone());
    catalog.reclaim_if_unprompted(sid);
    assert!(
        session_dir(&root, sid).exists(),
        "a session with a log keeps it"
    );
}

#[test]
fn test_reclaim_described_keeps() {
    let root = unique_root("keep-desc");
    let sid = SessionId::new();
    let store = FileDescriptorStore::new(root.clone());
    let mut descriptor = user_descriptor("/ws/a", None);
    descriptor.first_prompt = Some(PromptRecord {
        text: "ship it".into(),
        event_id: EventId::new(),
    });
    store
        .write_descriptor(sid, &descriptor)
        .expect("write descriptor");
    let catalog = SessionCatalog::from_root(root.clone());
    catalog.reclaim_if_unprompted(sid);
    assert!(
        session_dir(&root, sid).exists(),
        "a recorded task statement keeps the session"
    );
}

#[test]
fn test_list_titles_from_prompt() {
    let root = unique_root("list-title");
    let sid = SessionId::new();
    write_prompted(&root, sid);
    let adapter = catalog_adapter(&root);

    let resp = block_on(adapter.handle(&request(
        "session/list",
        1,
        serde_json::json!({ "cwd": "/ws/a" }),
    )));
    let parsed: ListSessionsResponse =
        serde_json::from_value(ok_result(resp)).expect("decode list response");
    assert_eq!(
        parsed.sessions[0].title.as_deref(),
        Some("ship it"),
        "an unnamed session is titled by its prompt"
    );
}

/// A client that holds a symbolic link to the workspace still finds its
/// sessions, because the request path is resolved before it is compared with
/// the stored one.
#[cfg(unix)]
#[test]
fn test_list_matches_linked_cwd() {
    let root = unique_root("list-link");
    let target = unique_root("list-link-target");
    fs::create_dir_all(&target).expect("target dir");
    let link = target.with_extension("link");
    symlink(&target, &link).expect("session link");
    let stored = dunce::canonicalize(&target).expect("canonical target");
    let sid = SessionId::new();
    write_session(&root, sid, &stored.to_string_lossy(), None);
    let adapter = catalog_adapter(&root);

    let resp = block_on(adapter.handle(&request(
        "session/list",
        1,
        serde_json::json!({ "cwd": link.to_string_lossy() }),
    )));
    let parsed: ListSessionsResponse =
        serde_json::from_value(ok_result(resp)).expect("decode list response");
    assert_eq!(
        parsed.sessions.len(),
        1,
        "a linked path resolves to the stored workspace"
    );
}

#[test]
fn test_reclaim_prompted_keeps() {
    let root = unique_root("keep");
    let sid = SessionId::new();
    write_prompted(&root, sid);
    let catalog = SessionCatalog::from_root(root.clone());
    catalog.reclaim_if_unprompted(sid);
    assert!(
        session_dir(&root, sid).exists(),
        "a prompted session keeps its history"
    );
}

/// A session the process is running is not deletable: the store must survive
/// under a live turn. Once the lifecycle releases it, the same delete
/// succeeds.
#[test]
fn test_delete_refuses_live_session() {
    let root = unique_root("delete-live");
    let sid = SessionId::new();
    write_session(&root, sid, "/ws/a", None);
    let dir = session_dir(&root, sid);
    let leases = SessionLeaseStore::new();
    leases.try_take_lease(sid).expect("lease taken");
    let catalog = Arc::new(SessionCatalog::from_root(root.clone()));
    let adapter =
        AcpAdapter::new(AcpxCapabilities::default(), 1, leases.clone()).with_catalog(catalog);

    let live = block_on(adapter.handle(&request(
        "session/delete",
        1,
        serde_json::json!({ "sessionId": sid.to_string() }),
    )));
    assert!(
        matches!(live, AcpResponse::Error { .. }),
        "a live session is refused"
    );
    assert!(dir.is_dir(), "the session directory survives the refusal");

    leases.set_state(sid, LifecycleState::Detached);
    let released = block_on(adapter.handle(&request(
        "session/delete",
        2,
        serde_json::json!({ "sessionId": sid.to_string() }),
    )));
    ok_result(released);
    assert!(!dir.exists(), "the released session is removed");
}

/// A session another process holds is not deletable either. The lease store
/// only knows sessions this connection opened, so the delete takes the disk
/// lock that both processes share; once the holder releases it, the same
/// delete succeeds.
#[test]
fn test_delete_refuses_held_lock() {
    let root = unique_root("delete-held");
    let sid = SessionId::new();
    write_session(&root, sid, "/ws/a", None);
    let dir = session_dir(&root, sid);
    let held = create_lock_file(&dir.join(LOCK_FILE)).expect("open the lock file");
    held.try_lock().expect("hold the session lock");
    let adapter = AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
        .with_catalog(Arc::new(SessionCatalog::from_root(root.clone())));

    let refused = block_on(adapter.handle(&request(
        "session/delete",
        1,
        serde_json::json!({ "sessionId": sid.to_string() }),
    )));
    match &refused {
        AcpResponse::Error { error, .. } => {
            assert_eq!(error.message, "session is open: close it before deleting");
        }
        AcpResponse::Result { .. } => panic!("a lock held elsewhere must be refused"),
    }
    assert!(dir.is_dir(), "the directory survives the refusal");

    drop(held);
    let released = block_on(adapter.handle(&request(
        "session/delete",
        2,
        serde_json::json!({ "sessionId": sid.to_string() }),
    )));
    ok_result(released);
    assert!(
        !dir.exists(),
        "the delete succeeds once the holder releases"
    );
}

/// A lock file that cannot be read as a file leaves the lock state unknown.
/// The delete refuses rather than guess, and names the file it could not read.
#[test]
fn test_delete_refuses_unreadable_lock() {
    let root = unique_root("delete-unknown");
    let sid = SessionId::new();
    write_session(&root, sid, "/ws/a", None);
    let dir = session_dir(&root, sid);
    fs::create_dir(dir.join(LOCK_FILE)).expect("a directory where the lock belongs");
    let adapter = catalog_adapter(&root);

    let refused = block_on(adapter.handle(&request(
        "session/delete",
        1,
        serde_json::json!({ "sessionId": sid.to_string() }),
    )));
    match &refused {
        AcpResponse::Error { error, .. } => {
            assert!(
                error.message.contains("cannot be checked"),
                "the refusal names the unreadable lock: {}",
                error.message
            );
            assert!(
                error
                    .message
                    .contains(&dir.join(LOCK_FILE).display().to_string()),
                "the refusal carries the lock path: {}",
                error.message
            );
        }
        AcpResponse::Result { .. } => panic!("an unreadable lock must be refused"),
    }
    assert!(dir.is_dir(), "the directory survives the refusal");
}

/// The reasoning ladder offered to a client follows the active model's
/// dialect, so a level the model cannot speak is not offered and a level it
/// can is.
#[test]
fn test_thought_levels_follow_model() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
        RunnerConfig {
            model: "deepseek-v4".into(),
            ..RunnerConfig::default()
        },
    );
    let options = session_config_options(&runner, &[]);
    let level = options
        .iter()
        .find(|o| o.id == "thought_level")
        .expect("the reasoning option is present");
    let SessionConfigKind::Select { options, .. } = &level.kind else {
        panic!("the reasoning option is a select");
    };
    let values: Vec<&str> = options.iter().map(|o| o.value.as_str()).collect();
    assert_eq!(values, vec!["default", "low", "high", "max"]);
}

/// A pick outside the model's ladder stays listed, so the current value names
/// an option the client can see rather than one it cannot select.
#[test]
fn test_active_effort_stays_listed() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")) as Arc<dyn ModelProvider>,
        ToolRegistry::new(),
        RunnerConfig {
            model: "deepseek-v4".into(),
            ..RunnerConfig::default()
        },
    );
    runner.set_effort(Some(EffortLevel::Medium));
    let options = session_config_options(&runner, &[]);
    let level = options
        .iter()
        .find(|o| o.id == "thought_level")
        .expect("the reasoning option is present");
    let SessionConfigKind::Select {
        current_value,
        options,
    } = &level.kind
    else {
        panic!("the reasoning option is a select");
    };
    let values: Vec<&str> = options.iter().map(|o| o.value.as_str()).collect();
    assert_eq!(values, vec!["default", "low", "medium", "high", "max"]);
    assert_eq!(current_value, "medium");
}
