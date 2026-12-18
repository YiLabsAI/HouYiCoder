//! Tests for this module.

use super::*;
use crate::acpx::AcpxCapabilities;
use crate::frontend::run::{ApprovalScope, StopReason};
use crate::mcp::McpConfigScope;
use crate::mcp::McpTransportKind;
use serde_json::Map;

#[test]
fn test_request_round_trips() {
    let req = AcpRequest::new(7, "initialize", serde_json::json!({"protocolVersion": 1}));
    let j = serde_json::to_string(&req).unwrap();
    assert_eq!(
        j,
        r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{"protocolVersion":1}}"#
    );
    let back: AcpRequest = serde_json::from_str(&j).unwrap();
    assert_eq!(back.method, "initialize");
    assert!(matches!(back.id, AcpRequestId::Number(7)));
}

#[test]
fn test_response_distinguishes_result_error() {
    let ok = AcpResponse::ok(
        AcpRequestId::Number(3),
        serde_json::json!({"stopReason":"end_turn"}),
    );
    let j = serde_json::to_string(&ok).unwrap();
    assert!(j.contains(r#""result":{"stopReason":"end_turn"}"#), "{j}");
    assert!(!j.contains("error"), "{j}");
    let back: AcpResponse = serde_json::from_str(&j).unwrap();
    assert!(matches!(back, AcpResponse::Result { .. }));

    let err = AcpResponse::err(
        AcpRequestId::Str("x".into()),
        AcpErrorCode::MethodNotFound,
        "no such",
    );
    let j2 = serde_json::to_string(&err).unwrap();
    assert!(j2.contains(r#""code":-32601"#), "{j2}");
    assert!(j2.contains(r#""message":"no such""#), "{j2}");
    let back2: AcpResponse = serde_json::from_str(&j2).unwrap();
    assert!(matches!(back2, AcpResponse::Error { .. }));
}

#[test]
fn test_notification_has_no_id() {
    let n = AcpNotification::new("session/update", serde_json::json!({"x": 1}));
    let j = serde_json::to_string(&n).unwrap();
    assert_eq!(
        j,
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"x":1}}"#
    );
    // A notification must not carry an id field.
    assert!(!j.contains(r#""id""#), "notification leaked an id: {j}");
}

#[test]
fn test_request_id_accepts_kinds() {
    for (json, expected) in [
        (r#"null"#, AcpRequestId::Null),
        (r#"42"#, AcpRequestId::Number(42)),
        (r#""abc""#, AcpRequestId::Str("abc".into())),
    ] {
        let id: AcpRequestId = serde_json::from_str(json).unwrap();
        assert_eq!(id, expected);
    }
}

#[test]
fn test_error_code_round_trips() {
    for code in [
        AcpErrorCode::ParseError,
        AcpErrorCode::MethodNotFound,
        AcpErrorCode::AuthRequired,
        AcpErrorCode::Other(-9999),
    ] {
        let v = serde_json::to_value(code).unwrap();
        assert!(v.is_number(), "{code:?} must serialize as a number");
        let back: AcpErrorCode = serde_json::from_value(v).unwrap();
        assert_eq!(back, code);
    }
}

#[test]
fn test_initialize_response_carries_meta() {
    let caps = AcpxCapabilities {
        streaming: true,
        cas: false,
        detach: true,
        ext_methods: vec!["_acpx/session/takeControl".into()],
    };
    let mut meta = Map::new();
    meta.insert("acpx".into(), serde_json::to_value(&caps).unwrap());
    let resp = InitializeResponse {
        protocol_version: 1,
        agent_capabilities: AgentCapabilities {
            load_session: true,
            ..Default::default()
        },
        auth_methods: Vec::new(),
        agent_info: Some(Implementation {
            name: "agent".into(),
            version: "0.1".into(),
            ..Default::default()
        }),
        meta: Some(meta),
    };
    let j = serde_json::to_string(&resp).unwrap();
    assert!(j.contains(r#""protocolVersion":1"#), "{j}");
    assert!(j.contains(r#""loadSession":true"#), "{j}");
    assert!(j.contains(r#""_meta":{"acpx":{"#), "{j}");
    assert!(j.contains(r#""streaming":true"#), "{j}");
    assert!(
        j.contains(r#""extMethods":["_acpx/session/takeControl"]"#),
        "{j}"
    );
    let back: InitializeResponse = serde_json::from_str(&j).unwrap();
    assert_eq!(back.protocol_version, 1);
    assert!(back.agent_capabilities.load_session);
    // The _meta.acpx block round-trips as raw JSON; the adapter decodes it
    // back to AcpxCapabilities on the client side.
    let back_caps: AcpxCapabilities =
        serde_json::from_value(back.meta.unwrap().get("acpx").unwrap().clone()).unwrap();
    assert_eq!(back_caps.ext_methods, caps.ext_methods);
}

#[test]
fn test_prompt_response_round_trips() {
    let resp = PromptResponse {
        stop_reason: StopReason::EndTurn,
        meta: None,
    };
    let j = serde_json::to_string(&resp).unwrap();
    assert_eq!(j, r#"{"stopReason":"end_turn"}"#);
    let back: PromptResponse = serde_json::from_str(&j).unwrap();
    assert!(matches!(back.stop_reason, StopReason::EndTurn));
}

#[test]
fn test_permission_outcome_double_nesting() {
    let cancelled = RequestPermissionResponse {
        outcome: RequestPermissionOutcome::Cancelled,
        meta: None,
    };
    let j = serde_json::to_string(&cancelled).unwrap();
    assert_eq!(j, r#"{"outcome":{"outcome":"cancelled"}}"#);
    let back: RequestPermissionResponse = serde_json::from_str(&j).unwrap();
    assert!(matches!(back.outcome, RequestPermissionOutcome::Cancelled));

    let selected = RequestPermissionResponse {
        outcome: RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
            option_id: "allow_once".into(),
            meta: None,
        }),
        meta: None,
    };
    let j2 = serde_json::to_string(&selected).unwrap();
    assert_eq!(
        j2,
        r#"{"outcome":{"outcome":"selected","optionId":"allow_once"}}"#
    );
}

#[test]
fn test_remember_label_states_lifetime() {
    assert_eq!(
        format_remember_label("cargo test commands", ApprovalScope::Session),
        "Yes, and don't ask again for cargo test commands (this session)"
    );
    assert_eq!(
        format_remember_label("cargo test commands", ApprovalScope::Workspace),
        "Yes, and don't ask again for cargo test commands (this workspace)"
    );
    assert_eq!(
        remember_lifetime_suffix(ApprovalScope::Session),
        Some(" (this session)")
    );
    assert_eq!(
        remember_lifetime_suffix(ApprovalScope::Workspace),
        Some(" (this workspace)")
    );
    assert_eq!(remember_lifetime_suffix(ApprovalScope::Once), None);
    assert_eq!(
        format_remember_label("cargo test commands", ApprovalScope::Once),
        APPROVAL_YES_LABEL
    );
}

#[test]
fn test_ext_request_prefixes_method() {
    let r = AcpRequest::ext_request(
        1,
        "acpx/session/takeControl",
        serde_json::json!({"force": true}),
    );
    let j = serde_json::to_string(&r).unwrap();
    assert!(j.contains(r#""method":"_acpx/session/takeControl""#), "{j}");
    assert!(j.contains(r#""params":{"force":true}"#), "{j}");
}

/// The load-session response carries the same typed mode state and config
/// option list session/new reports, so a reattaching client learns what it may
/// switch from the load reply as well. The wire field names stay modes and
/// configOptions; only the representation is typed rather than raw JSON.
#[test]
fn test_load_response_serializes() {
    let resp = LoadSessionResponse {
        modes: Some(SessionModeState {
            current_mode_id: "auto".into(),
            available_modes: vec![SessionMode {
                id: "auto".into(),
                name: "Auto".into(),
                description: None,
                meta: None,
            }],
            meta: None,
        }),
        config_options: Some(vec![SessionConfigOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: Some("model".into()),
            kind: SessionConfigKind::Select {
                current_value: "m1".into(),
                options: vec![SessionConfigSelectOption {
                    value: "m1".into(),
                    name: "m1".into(),
                    description: None,
                    meta: None,
                }],
            },
            meta: None,
        }]),
        meta: None,
    };
    let j = serde_json::to_string(&resp).unwrap();
    assert!(j.contains(r#""modes":{"currentModeId":"auto""#), "{j}");
    assert!(j.contains(r#""configOptions"#), "{j}");
    assert!(j.contains(r#""id":"model""#), "{j}");
    let back: LoadSessionResponse = serde_json::from_str(&j).unwrap();
    assert_eq!(
        back.modes.as_ref().map(|m| m.current_mode_id.as_str()),
        Some("auto")
    );
    assert_eq!(back.config_options.as_ref().map(Vec::len), Some(1));
}

/// A load response written by the earlier scaffold carried modes and
/// configOptions as raw JSON with the same wire field names. The typed form
/// must still read that payload, so a response in flight across an upgrade
/// does not fail to decode.
#[test]
fn test_load_response_reads_legacy() {
    let legacy = r#"{
        "modes": {
            "currentModeId": "manual",
            "availableModes": [{"id": "manual", "name": "Manual"}]
        },
        "configOptions": [{
            "id": "model",
            "name": "Model",
            "type": "select",
            "currentValue": "m1",
            "options": [{"value": "m1", "name": "m1"}]
        }]
    }"#;
    let back: LoadSessionResponse = serde_json::from_str(legacy).expect("legacy payload decodes");
    assert_eq!(
        back.modes.as_ref().map(|m| m.current_mode_id.as_str()),
        Some("manual")
    );
    assert_eq!(back.config_options.as_ref().map(Vec::len), Some(1));
}

#[test]
fn test_stdio_server_maps() {
    let request: NewSessionRequest = serde_json::from_value(serde_json::json!({
        "cwd": "/proj",
        "mcpServers": [{
            "name": "docs",
            "command": "mcp-docs",
            "args": ["--root", "site"],
            "env": [{ "name": "TOKEN", "value": "t" }]
        }]
    }))
    .expect("a stdio server entry decodes");
    let scoped = request
        .mcp_servers
        .into_iter()
        .next()
        .unwrap()
        .into_scoped();
    assert_eq!(scoped.name, "docs");
    assert_eq!(scoped.scope, McpConfigScope::Client);
    assert!(!scoped.disabled);
    assert_eq!(scoped.transport.endpoint, "mcp-docs");
    assert_eq!(scoped.transport.arguments, ["--root", "site"]);
    assert_eq!(
        scoped
            .transport
            .environment
            .get("TOKEN")
            .map(String::as_str),
        Some("t")
    );
}

#[test]
fn test_http_server_maps() {
    let request: NewSessionRequest = serde_json::from_value(serde_json::json!({
        "cwd": "/proj",
        "mcpServers": [{
            "type": "http",
            "name": "remote",
            "url": "https://mcp.example/v1",
            "headers": [{ "name": "Authorization", "value": "Bearer x" }]
        }]
    }))
    .expect("an http server entry decodes");
    let scoped = request
        .mcp_servers
        .into_iter()
        .next()
        .unwrap()
        .into_scoped();
    assert_eq!(scoped.name, "remote");
    assert_eq!(scoped.transport.endpoint, "https://mcp.example/v1");
    assert_eq!(
        scoped
            .transport
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer x")
    );
}

#[test]
fn test_sse_server_maps() {
    let request: NewSessionRequest = serde_json::from_value(serde_json::json!({
        "cwd": "/proj",
        "mcpServers": [{
            "type": "sse",
            "name": "stream",
            "url": "https://sse.example/v1"
        }]
    }))
    .expect("an sse server entry decodes");
    let scoped = request
        .mcp_servers
        .into_iter()
        .next()
        .unwrap()
        .into_scoped();
    assert_eq!(scoped.name, "stream");
    assert_eq!(scoped.transport.endpoint, "https://sse.example/v1");
    assert_eq!(scoped.transport.kind, McpTransportKind::Http);
}

#[test]
fn test_elicitation_request_shape() {
    let field = ElicitationField::choice(
        "Storage".to_string(),
        "Which database?".to_string(),
        vec![ElicitationChoice {
            value: "sqlite".to_string(),
            title: "sqlite".to_string(),
            description: None,
        }],
    );
    let schema = ElicitationSchema::new().field("Which database?".to_string(), field);
    let request = CreateElicitationRequest::new(
        "s1".to_string(),
        "Answer the agent's questions.".to_string(),
        schema,
    );
    let value = serde_json::to_value(&request).expect("form serializes");
    assert_eq!(value["mode"], "form");
    assert_eq!(value["sessionId"], "s1");
    assert_eq!(value["requestedSchema"]["type"], "object");
    let field = &value["requestedSchema"]["properties"]["Which database?"];
    assert_eq!(field["type"], "string");
    assert_eq!(field["title"], "Storage");
    assert_eq!(field["oneOf"][0]["const"], "sqlite");
    assert_eq!(value["requestedSchema"]["required"][0], "Which database?");
}

#[test]
fn test_elicitation_capability_decodes() {
    let caps: ClientCapabilities = serde_json::from_value(serde_json::json!({
        "fs": {"readTextFile": true, "writeTextFile": false},
        "elicitation": {"form": {}}
    }))
    .expect("capabilities decode");
    assert!(
        caps.elicitation
            .as_ref()
            .and_then(|caps| caps.form.as_ref())
            .is_some()
    );

    let quiet: ClientCapabilities =
        serde_json::from_value(serde_json::json!({})).expect("capabilities decode");
    assert!(quiet.elicitation.is_none());

    let null: ClientCapabilities = serde_json::from_value(serde_json::json!({"elicitation": null}))
        .expect("a null capability decodes as absent");
    assert!(null.elicitation.is_none());
}

#[test]
fn test_elicitation_actions_decode() {
    let accept: ElicitationAction = serde_json::from_value(serde_json::json!({
        "action": "accept",
        "content": {"Which database?": "sqlite"}
    }))
    .expect("accept decodes");
    match accept {
        ElicitationAction::Accept { content } => {
            let content = content.expect("accept carries content");
            assert_eq!(content["Which database?"], "sqlite");
        }
        other => panic!("expected accept, got {other:?}"),
    }

    let decline: ElicitationAction =
        serde_json::from_value(serde_json::json!({"action": "decline"})).expect("decline decodes");
    assert!(matches!(decline, ElicitationAction::Decline));

    let future: ElicitationAction =
        serde_json::from_value(serde_json::json!({"action": "expand"})).expect("unknown decodes");
    assert!(matches!(future, ElicitationAction::Unknown));
}
