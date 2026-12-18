//! Cross-decode fidelity: the protocol layer SessionUpdate copy decodes the
//! exact JSON the agent-client-protocol crate emits, and vice versa.
//! This is the ACP-fidelity gate: a peer using the real ACP SDK produces JSON
//! our protocol layer accepts, and our protocol layer produces JSON a peer with
//! the real ACP SDK accepts.
//!
//! Semantic comparison only, since our copy intentionally omits optional
//! fields such as annotations, uri, message_id, and the monetary cost on usage
//! updates, and skips default-valued fields. Bit-equality would fail but the
//! fields both sides carry must match. The one _meta we do emit is a tool-call
//! duration under the acpx namespace, which a peer reads as a key rather than
//! a root field. Each variant is tested in both directions, ACP to ours and
//! ours to ACP.
//!
//! The SDK reorganized its schema types under schema::v1 in the 2.0 release;
//! the v1 module is the stable wire this gate targets.
//!
//! Feature-gated: the agent-client-protocol dev-dep pulls the schema crate
//! and its serde machinery, whose cold compile pushes the workspace
//! test-compile past the 120s gate. Run with the acp-cross-decode feature
//! enabled; the default test pass skips this file so the gate stays fast. The
//! fidelity gate runs when the protocol mirror changes or on CI, not on every
//! commit.

#![cfg(feature = "acp-cross-decode")]

use std::collections::BTreeMap;

use acp::Content;
use acp::ContentBlock;
use acp::ContentChunk;
use acp::Cost;
use acp::CreateElicitationRequest as AcpElicitationRequest;
use acp::CreateElicitationResponse as AcpElicitationResponse;
use acp::Diff as AcpDiff;
use acp::ElicitationAcceptAction as AcpElicitationAccept;
use acp::ElicitationAction as AcpElicitationAction;
use acp::ElicitationContentValue as AcpElicitationContent;
use acp::ElicitationMode as AcpElicitationMode;
use acp::ElicitationPropertySchema as AcpPropertySchema;
use acp::ElicitationScope as AcpElicitationScope;
use acp::ImageContent;
use acp::MultiSelectItems as AcpMultiSelectItems;
use acp::PermissionOption;
use acp::PermissionOptionKind;
use acp::SessionUpdate;
use acp::SetSessionConfigOptionResponse as AcpSetSessionConfigOptionResponse;
use acp::SetSessionModeResponse as AcpSetSessionModeResponse;
use acp::TextContent;
use acp::ToolCall;
use acp::ToolCallContent;
use acp::ToolCallId;
use acp::ToolCallStatus;
use acp::ToolCallUpdate;
use acp::ToolCallUpdateFields;
use acp::UsageUpdate;
use agent_client_protocol::schema::v1 as acp;
use houyicoder_protocol::acp_wire::{
    AcpSessionSummary as OurAcpSessionSummary, AuthenticateRequest as OurAuthenticateRequest,
    ClientCapabilities as OurClientCapabilities, CloseSessionRequest as OurCloseSessionRequest,
    CloseSessionResponse as OurCloseSessionResponse,
    CreateElicitationRequest as OurElicitationCreateRequest,
    DeleteSessionRequest as OurDeleteSessionRequest, ElicitationAction as OurElicitationAction,
    ElicitationChoice as OurElicitationChoice, ElicitationField as OurElicitationField,
    ElicitationSchema as OurElicitationSchema, ListSessionsRequest as OurListSessionsRequest,
    ListSessionsResponse as OurListSessionsResponse, LogoutRequest as OurLogoutRequest,
    PermissionOption as OurPermissionOption, PermissionOptionKind as OurPermissionOptionKind,
    ResumeSessionRequest as OurResumeSessionRequest,
    SetSessionConfigOptionResponse as OurSetSessionConfigOptionResponse,
    SetSessionModeResponse as OurSetSessionModeResponse,
};
use houyicoder_protocol::frontend::run::{
    ApprovalScope as OurApprovalScope, ContentBlock as OurContentBlock,
};
use houyicoder_protocol::frontend::session_update::{
    ContentChunk as OurContentChunk, SessionUpdate as OurSessionUpdate, ToolCall as OurToolCall,
    ToolCallStatus as OurToolCallStatus, ToolCallUpdate as OurToolCallUpdate,
    ToolCallUpdateFields as OurToolCallUpdateFields, UsageUpdate as OurUsageUpdate,
};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Serialize an ACP value, decode into our mirror, and return the parsed
/// ours-side value. Panics on any serde failure — the two shapes must be
/// compatible.
fn acp_to_ours(acp_val: &SessionUpdate) -> OurSessionUpdate {
    let json = serde_json::to_string(acp_val).expect("ACP serialize");
    serde_json::from_str(&json).expect("decode into ours")
}

/// Serialize one of our values, decode into the ACP type, and return the
/// parsed ACP value. Panics on any serde failure.
fn ours_to_acp(ours: &OurSessionUpdate) -> SessionUpdate {
    let json = serde_json::to_string(ours).expect("ours serialize");
    serde_json::from_str(&json).expect("decode into ACP")
}

// ---------------------------------------------------------------------------
// AgentMessageChunk — Text content block
// ---------------------------------------------------------------------------

#[test]
fn test_acp_ours_agent_text() {
    let acp_val = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
        TextContent::new("hello"),
    )));
    let ours = acp_to_ours(&acp_val);
    match &ours {
        OurSessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            OurContentBlock::Text { text } => assert_eq!(text, "hello"),
            _ => panic!("expected text content block, got {:?}", chunk.content),
        },
        _ => panic!("expected AgentMessageChunk, got {ours:?}"),
    }
}

#[test]
fn test_ours_acp_agent_text() {
    let ours = OurSessionUpdate::AgentMessageChunk(OurContentChunk::new(OurContentBlock::Text {
        text: "hello".into(),
    }));
    let acp_val = ours_to_acp(&ours);
    match acp_val {
        SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
            ContentBlock::Text(tc) => assert_eq!(tc.text, "hello"),
            _ => panic!("expected text content block"),
        },
        _ => panic!("expected AgentMessageChunk"),
    }
}

// ---------------------------------------------------------------------------
// UserMessageChunk + AgentThoughtChunk — same shape, different tag
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// AgentMessageChunk — Image content block (camelCase mimeType fidelity)
// ---------------------------------------------------------------------------

#[test]
fn test_acp_ours_agent_image() {
    // ACP ImageContent emits data + mimeType (camelCase). Our mirror must
    // decode mimeType into mime_type; this regressed before the field rename.
    let acp_val = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Image(
        ImageContent::new("b64", "image/png"),
    )));
    let ours = acp_to_ours(&acp_val);
    match &ours {
        OurSessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            OurContentBlock::Image { data, mime_type } => {
                assert_eq!(data, "b64");
                assert_eq!(mime_type, "image/png");
            }
            _ => panic!("expected image content block, got {:?}", chunk.content),
        },
        _ => panic!("expected AgentMessageChunk, got {ours:?}"),
    }
}

#[test]
fn test_ours_acp_agent_image() {
    let ours = OurSessionUpdate::AgentMessageChunk(OurContentChunk::new(OurContentBlock::Image {
        data: "b64".into(),
        mime_type: "image/png".into(),
    }));
    let acp_val = ours_to_acp(&ours);
    match acp_val {
        SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
            ContentBlock::Image(img) => {
                assert_eq!(img.data, "b64");
                assert_eq!(img.mime_type, "image/png");
            }
            _ => panic!("expected image content block"),
        },
        _ => panic!("expected AgentMessageChunk"),
    }
}

#[test]
fn test_acp_ours_user_text() {
    let acp_val = SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
        TextContent::new("user says"),
    )));
    let ours = acp_to_ours(&acp_val);
    match &ours {
        OurSessionUpdate::UserMessageChunk(chunk) => match &chunk.content {
            OurContentBlock::Text { text } => assert_eq!(text, "user says"),
            _ => panic!("expected text content block"),
        },
        _ => panic!("expected UserMessageChunk, got {ours:?}"),
    }
}

#[test]
fn test_ours_acp_thought_text() {
    let ours = OurSessionUpdate::AgentThoughtChunk(OurContentChunk::new(OurContentBlock::Text {
        text: "thinking".into(),
    }));
    let acp_val = ours_to_acp(&ours);
    match acp_val {
        SessionUpdate::AgentThoughtChunk(chunk) => match chunk.content {
            ContentBlock::Text(tc) => assert_eq!(tc.text, "thinking"),
            _ => panic!("expected text content block"),
        },
        _ => panic!("expected AgentThoughtChunk"),
    }
}

// ---------------------------------------------------------------------------
// ToolCall — tool_call_id + title + raw_input + status
// ---------------------------------------------------------------------------

#[test]
fn test_acp_ours_tool_call() {
    let acp_val = SessionUpdate::ToolCall(
        ToolCall::new(ToolCallId::new("toolu_1"), "bash")
            .raw_input(serde_json::json!("ls"))
            .status(ToolCallStatus::InProgress),
    );
    let ours = acp_to_ours(&acp_val);
    match &ours {
        OurSessionUpdate::ToolCall(tc) => {
            assert_eq!(tc.tool_call_id.0, "toolu_1", "tool_call_id");
            assert_eq!(tc.title, "bash", "title");
            assert_eq!(tc.status, OurToolCallStatus::InProgress, "status");
            assert_eq!(tc.raw_input, Some(Value::String("ls".into())), "raw_input");
        }
        _ => panic!("expected ToolCall, got {ours:?}"),
    }
}

#[test]
fn test_ours_acp_tool_call() {
    let ours = OurSessionUpdate::ToolCall(
        OurToolCall::new("toolu_1", "bash")
            .raw_input(Value::String("ls".into()))
            .status(OurToolCallStatus::InProgress),
    );
    let acp_val = ours_to_acp(&ours);
    match acp_val {
        SessionUpdate::ToolCall(tc) => {
            assert_eq!(tc.tool_call_id.0.as_ref(), "toolu_1", "tool_call_id");
            assert_eq!(tc.title, "bash", "title");
            assert_eq!(tc.status, ToolCallStatus::InProgress, "status");
            assert_eq!(tc.raw_input, Some(serde_json::json!("ls")), "raw_input");
        }
        _ => panic!("expected ToolCall"),
    }
}

// ---------------------------------------------------------------------------
// ToolCallUpdate — status=Completed + raw_output (flattened fields)
// ---------------------------------------------------------------------------

#[test]
fn test_acp_ours_tool_update() {
    let acp_val = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::new("toolu_1"),
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .raw_output(serde_json::json!("ok")),
    ));
    let ours = acp_to_ours(&acp_val);
    match &ours {
        OurSessionUpdate::ToolCallUpdate(upd) => {
            assert_eq!(upd.tool_call_id.0, "toolu_1", "tool_call_id");
            assert_eq!(
                upd.fields.status,
                Some(OurToolCallStatus::Completed),
                "status"
            );
            assert_eq!(
                upd.fields.raw_output,
                Some(Value::String("ok".into())),
                "raw_output"
            );
            // Fields are flattened, not nested under a fields key.
            let json = serde_json::to_string(&ours).expect("reserialize");
            assert!(
                !json.contains(r#""fields""#),
                "fields must be flattened: {json}"
            );
        }
        _ => panic!("expected ToolCallUpdate, got {ours:?}"),
    }
}

/// A tool update carrying partial output content crosses both ways: the
/// official peer's content block decodes into ours, and ours decodes into the
/// peer's, with the text intact.
#[test]
fn test_tool_update_content_crosses() {
    let acp_val = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::new("toolu_1"),
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::InProgress)
            .content(vec![ToolCallContent::Content(Content::new(
                ContentBlock::Text(TextContent::new("partial output")),
            ))]),
    ));
    let ours = acp_to_ours(&acp_val);
    let OurSessionUpdate::ToolCallUpdate(update) = &ours else {
        panic!("expected ToolCallUpdate, got {ours:?}");
    };
    let text = serde_json::to_string(&update.fields.content).expect("content serializes");
    assert!(text.contains("partial output"), "content carried: {text}");

    let back = ours_to_acp(&ours);
    let SessionUpdate::ToolCallUpdate(update) = back else {
        panic!("expected ToolCallUpdate");
    };
    let text = serde_json::to_string(&update.fields.content).expect("content serializes");
    assert!(text.contains("partial output"), "content returned: {text}");
}

#[test]
fn test_tool_update_diff_crosses() {
    // A file diff crosses both ways: the peer Diff decodes into ours and
    // back, carrying the path and the before/after text.
    let acp_val = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        ToolCallId::new("toolu_1"),
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![ToolCallContent::Diff(
                AcpDiff::new("/abs/a.rs", "new").old_text("old"),
            )]),
    ));
    let ours = acp_to_ours(&acp_val);
    let OurSessionUpdate::ToolCallUpdate(update) = &ours else {
        panic!("expected ToolCallUpdate, got {ours:?}");
    };
    let text = serde_json::to_string(&update.fields.content).expect("content serializes");
    assert!(text.contains(r#""type":"diff""#), "diff tag: {text}");
    assert!(text.contains(r#""oldText":"old""#), "old text: {text}");
    assert!(text.contains(r#""newText":"new""#), "new text: {text}");

    let back = ours_to_acp(&ours);
    let SessionUpdate::ToolCallUpdate(update) = back else {
        panic!("expected ToolCallUpdate");
    };
    let text = serde_json::to_string(&update.fields.content).expect("content serializes");
    assert!(text.contains("/abs/a.rs"), "path returned: {text}");
    assert!(
        text.contains(r#""newText":"new""#),
        "new text returned: {text}"
    );
}

#[test]
fn test_ours_acp_tool_update() {
    let ours = OurSessionUpdate::ToolCallUpdate(OurToolCallUpdate::new(
        "toolu_1",
        OurToolCallUpdateFields::new()
            .status(OurToolCallStatus::Completed)
            .raw_output(Value::String("ok".into())),
    ));
    let acp_val = ours_to_acp(&ours);
    match acp_val {
        SessionUpdate::ToolCallUpdate(upd) => {
            assert_eq!(upd.tool_call_id.0.as_ref(), "toolu_1", "tool_call_id");
            assert_eq!(upd.fields.status, Some(ToolCallStatus::Completed), "status");
            assert_eq!(
                upd.fields.raw_output,
                Some(serde_json::json!("ok")),
                "raw_output"
            );
        }
        _ => panic!("expected ToolCallUpdate"),
    }
}

/// The raw tool name our call carries sits in a key the official peer does not
/// model. Decoding our call into the peer must still succeed because it ignores
/// unknown keys, and decoding a peer call that omits the name into ours leaves
/// the name unset rather than failing.
#[test]
fn test_tool_call_name_crosses() {
    let ours = OurSessionUpdate::ToolCall(OurToolCall::new("toolu_1", "Run: ls").name("bash"));
    // The name is an extension the peer does not model, so the discriminating
    // check is the wire JSON: ours must serialize the raw tool name, and a
    // payload carrying it must decode back with the name intact.
    let wire = serde_json::to_value(&ours).expect("serialize ours");
    assert_eq!(wire["name"], serde_json::json!("bash"), "{wire}");
    let decoded: OurSessionUpdate = serde_json::from_value(wire).expect("decode back");
    let OurSessionUpdate::ToolCall(call) = decoded else {
        panic!("expected ToolCall");
    };
    assert_eq!(call.name.as_deref(), Some("bash"), "name survives the wire");
    // The peer still decodes our frame: it ignores the unknown name key.
    let acp_val = ours_to_acp(&ours);
    let SessionUpdate::ToolCall(peer) = acp_val else {
        panic!("expected ToolCall");
    };
    assert_eq!(peer.title, "Run: ls", "title survives the peer decode");
    // A peer call models no name, so decoding it into ours leaves the name
    // unset rather than inventing one.
    let peer_call = SessionUpdate::ToolCall(ToolCall::new(ToolCallId::new("toolu_2"), "Read src"));
    let OurSessionUpdate::ToolCall(call) = acp_to_ours(&peer_call) else {
        panic!("expected ToolCall");
    };
    assert_eq!(call.name, None, "peer call carries no name");
}

/// The duration we record on a completion update rides _meta, a key the
/// official peer does not model. The peer decodes our update without tripping
/// on the extra metadata, and each side keeps the status it depends on.
#[test]
fn test_duration_meta_crosses() {
    let ours = OurSessionUpdate::ToolCallUpdate(
        OurToolCallUpdate::new(
            "toolu_1",
            OurToolCallUpdateFields::new().status(OurToolCallStatus::Completed),
        )
        .duration_ms(1250),
    );
    let acp_val = ours_to_acp(&ours);
    let SessionUpdate::ToolCallUpdate(upd) = acp_val else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(upd.fields.status, Some(ToolCallStatus::Completed), "status");
    // The peer preserves unknown _meta, so a strict client sees the duration
    // under _meta.acpx rather than a nonstandard root field.
    let root = serde_json::to_value(&upd).expect("serialize peer");
    assert_eq!(root["_meta"]["acpx"]["durationMs"], serde_json::json!(1250));
    assert!(
        root.get("durationMs").is_none(),
        "duration must not sit at the root: {root}"
    );
}

// ---------------------------------------------------------------------------
// Unstable message_id is ignored on decode
// ---------------------------------------------------------------------------

#[test]
fn test_ignores_acp_message_id() {
    // ACP ContentChunk carries an optional message_id field. Our mirror omits
    // it; serde must ignore the extra key so decode parity holds.
    let acp_val = SessionUpdate::AgentMessageChunk(
        ContentChunk::new(ContentBlock::Text(TextContent::new("chunk"))).message_id("msg-uuid-1"),
    );
    let json = serde_json::to_string(&acp_val).expect("ACP serialize");
    assert!(
        json.contains(r#""messageId":"msg-uuid-1""#),
        "ACP must emit messageId with unstable feature: {json}"
    );
    let ours: OurSessionUpdate = serde_json::from_str(&json).expect("decode ignores messageId");
    match &ours {
        OurSessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            OurContentBlock::Text { text } => assert_eq!(text, "chunk"),
            _ => panic!("expected text content block"),
        },
        _ => panic!("expected AgentMessageChunk, got {ours:?}"),
    }
    // Re-serializing ours must NOT carry messageId — we never emit it.
    let our_json = serde_json::to_string(&ours).expect("reserialize");
    assert!(
        !our_json.contains("messageId"),
        "ours must not emit messageId: {our_json}"
    );
}

// ---------------------------------------------------------------------------
// _meta and annotations are ignored on decode
// ---------------------------------------------------------------------------

#[test]
fn test_ignores_acp_meta_annotations() {
    // ACP TextContent may carry annotations and _meta. Our mirror omits
    // both; serde must ignore them so decode parity holds.
    let json = r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi","annotations":{"priority":0.5},"_meta":{"x":1}}}"#;
    let ours: OurSessionUpdate = serde_json::from_str(json).expect("decode peer shape");
    match &ours {
        OurSessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            OurContentBlock::Text { text } => assert_eq!(text, "hi"),
            _ => panic!("expected text content block"),
        },
        _ => panic!("expected AgentMessageChunk, got {ours:?}"),
    }
}

// ---------------------------------------------------------------------------
// UsageUpdate — used + size (monetary cost ignored on decode)
// ---------------------------------------------------------------------------

#[test]
fn test_acp_ours_usage_update() {
    let acp_val = SessionUpdate::UsageUpdate(UsageUpdate::new(1200, 200_000));
    let ours = acp_to_ours(&acp_val);
    match &ours {
        OurSessionUpdate::UsageUpdate(usage) => {
            assert_eq!(usage.used, 1200, "used");
            assert_eq!(usage.size, 200_000, "size");
        }
        _ => panic!("expected UsageUpdate, got {ours:?}"),
    }
}

#[test]
fn test_ignores_acp_usage_cost() {
    // A peer may attach a monetary cost; our mirror stays token-based and
    // must decode the update while ignoring the cost object.
    let acp_val =
        SessionUpdate::UsageUpdate(UsageUpdate::new(1200, 200_000).cost(Cost::new(0.03, "USD")));
    let json = serde_json::to_string(&acp_val).expect("ACP serialize");
    assert!(json.contains(r#""cost""#), "ACP must emit cost: {json}");
    let ours: OurSessionUpdate = serde_json::from_str(&json).expect("decode ignores cost");
    match &ours {
        OurSessionUpdate::UsageUpdate(usage) => {
            assert_eq!(usage.used, 1200, "used");
            assert_eq!(usage.size, 200_000, "size");
        }
        _ => panic!("expected UsageUpdate, got {ours:?}"),
    }
}

#[test]
fn test_ours_acp_usage_update() {
    let ours = OurSessionUpdate::UsageUpdate(OurUsageUpdate {
        used: 1200,
        size: 200_000,
        meta: None,
    });
    let acp_val = ours_to_acp(&ours);
    match acp_val {
        SessionUpdate::UsageUpdate(usage) => {
            assert_eq!(usage.used, 1200, "used");
            assert_eq!(usage.size, 200_000, "size");
            assert!(usage.cost.is_none(), "ours never emits cost");
        }
        _ => panic!("expected UsageUpdate"),
    }
}

// ---------------------------------------------------------------------------
// Unknown SessionUpdate variant is rejected (not silently dropped)
// ---------------------------------------------------------------------------

#[test]
fn test_unknown_session_update_fails() {
    // A variant our copy does not model must fail to decode — it is not
    // silently dropped to a default. This catches a peer emitting a variant
    // we have no representation for.
    let json = r#"{"sessionUpdate":"holographic_projection_update"}"#;
    let result: Result<OurSessionUpdate, _> = serde_json::from_str(json);
    assert!(
        result.is_err(),
        "unknown variant must not decode successfully"
    );
}

// ---------------------------------------------------------------------------
// set_mode / set_config_option response bodies mirror schema 1.5
// ---------------------------------------------------------------------------

/// session/set_mode replies with an empty body (only _meta); a stock client
/// decoding the official SetSessionModeResponse accepts our reply and vice
/// versa.
#[test]
fn test_mode_response_round_trip() {
    let acp_val = AcpSetSessionModeResponse::default();
    let json = serde_json::to_string(&acp_val).expect("ACP serialize");
    let ours: OurSetSessionModeResponse = serde_json::from_str(&json).expect("decode into ours");
    assert!(ours.meta.is_none());
    let back = serde_json::to_string(&ours).expect("ours serialize");
    assert_eq!(back, "{}");
}

/// session/set_config_option replies with the config options set wrapped in
/// configOptions, matching the official SetSessionConfigOptionResponse.
#[test]
fn test_config_response_round_trip() {
    let ours = OurSetSessionConfigOptionResponse::default();
    let json = serde_json::to_string(&ours).expect("ours serialize");
    let acp_val: AcpSetSessionConfigOptionResponse =
        serde_json::from_str(&json).expect("decode into ACP");
    assert!(acp_val.config_options.is_empty());
    let value = serde_json::json!({
        "configOptions": [{
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": "m1",
            "options": [{"value": "m1", "name": "m1"}]
        }]
    });
    let parsed: OurSetSessionConfigOptionResponse =
        serde_json::from_value(value).expect("decode wrapped response");
    assert_eq!(parsed.config_options.len(), 1);
    assert_eq!(parsed.config_options[0].id, "model");
}

/// A permission option carries a scope the official schema does not name. A
/// peer using the official SDK ignores the field on decode and never sends
/// it, so the fields both sides carry match, and the scope survives our own
/// round-trip. This is the additive-field guarantee a remember option rests
/// on: the lifetime it promises is visible to peers that know it and invisible
/// to peers that do not.
#[test]
fn test_permission_option_carries_scope() {
    let our = OurPermissionOption {
        option_id: "allow_always".into(),
        name: "Yes, and don't ask again for cargo test commands (this workspace)".into(),
        kind: OurPermissionOptionKind::AllowAlways,
        scope: Some(OurApprovalScope::Workspace),
        meta: None,
    };
    let json = serde_json::to_value(&our).expect("encode our option");
    assert_eq!(json["scope"], "workspace");
    assert_eq!(json["kind"], "allow_always");
    assert_eq!(json["optionId"], "allow_always");

    // The official schema decodes the fields it knows and ignores scope.
    let acp_opt: PermissionOption =
        serde_json::from_value(json).expect("official schema ignores scope");
    assert_eq!(acp_opt.option_id.0.as_ref(), "allow_always");
    assert_eq!(
        acp_opt.name,
        "Yes, and don't ask again for cargo test commands (this workspace)"
    );
    assert_eq!(acp_opt.kind, PermissionOptionKind::AllowAlways);

    // An official option (no scope) decodes into ours with scope None.
    let acp_json = serde_json::json!({
        "optionId": "allow_once",
        "name": "Yes",
        "kind": "allow_once",
    });
    let back: OurPermissionOption =
        serde_json::from_value(acp_json).expect("decode official option");
    assert_eq!(back.option_id, "allow_once");
    assert_eq!(back.kind, OurPermissionOptionKind::AllowOnce);
    assert!(back.scope.is_none(), "a peer that omits scope reads none");
}

// ---------------------------------------------------------------------------
// Session lifecycle requests and responses (session/list, delete, close,
// resume, authenticate, logout). Fork is omitted because the schema crate
// gates its fork types behind an unstable feature the dev-dep does not enable.
// ---------------------------------------------------------------------------

#[test]
fn test_list_sessions_cross_decode() {
    let official = serde_json::json!({
        "sessions": [
            {
                "sessionId": "sess-1",
                "cwd": "/workspace",
                "title": "Fix the flaky test",
                "updatedAt": "2026-12-13T10:00:00Z"
            }
        ],
        "nextCursor": "cursor-9"
    });
    let ours: OurListSessionsResponse =
        serde_json::from_value(official.clone()).expect("ours decodes official list response");
    assert_eq!(ours.sessions.len(), 1);
    assert_eq!(ours.sessions[0].session_id, "sess-1");
    assert_eq!(ours.sessions[0].cwd, "/workspace");
    assert_eq!(ours.next_cursor.as_deref(), Some("cursor-9"));
    let _official: acp::ListSessionsResponse =
        serde_json::from_value(official).expect("official decodes its own list response");

    let summary = OurAcpSessionSummary {
        session_id: "sess-2".into(),
        cwd: "/workspace".into(),
        ..Default::default()
    };
    let ours_resp = OurListSessionsResponse {
        sessions: vec![summary],
        next_cursor: None,
        meta: None,
    };
    let js = serde_json::to_value(&ours_resp).expect("ours serialize");
    let official_resp: acp::ListSessionsResponse =
        serde_json::from_value(js).expect("official decodes our list response");
    assert_eq!(official_resp.sessions.len(), 1);

    let req = OurListSessionsRequest {
        cwd: Some("/workspace".into()),
        cursor: Some("cursor-9".into()),
        meta: None,
    };
    let js = serde_json::to_value(&req).expect("ours serialize request");
    let official_req: acp::ListSessionsRequest =
        serde_json::from_value(js).expect("official decodes our list request");
    assert_eq!(official_req.cursor.as_deref(), Some("cursor-9"));
}

#[test]
fn test_delete_session_roundtrip() {
    let official = serde_json::json!({ "sessionId": "sess-1" });
    let ours: OurDeleteSessionRequest =
        serde_json::from_value(official.clone()).expect("ours decodes official delete");
    assert_eq!(ours.session_id, "sess-1");
    let _official: acp::DeleteSessionRequest =
        serde_json::from_value(official).expect("official decodes delete");

    let js = serde_json::to_value(&ours).expect("ours serialize");
    let official: acp::DeleteSessionRequest =
        serde_json::from_value(js).expect("official decodes our delete");
    assert_eq!(official.session_id.0.as_ref(), "sess-1");
}

#[test]
fn test_close_session_roundtrip() {
    let official = serde_json::json!({ "sessionId": "sess-1" });
    let ours: OurCloseSessionRequest =
        serde_json::from_value(official.clone()).expect("ours decodes official close");
    assert_eq!(ours.session_id, "sess-1");
    let _official: acp::CloseSessionRequest =
        serde_json::from_value(official).expect("official decodes close");

    let js = serde_json::to_value(&ours).expect("ours serialize");
    let _official: acp::CloseSessionRequest =
        serde_json::from_value(js).expect("official decodes our close");

    let ours_resp = OurCloseSessionResponse::default();
    let js = serde_json::to_value(&ours_resp).expect("ours serialize response");
    let _official: acp::CloseSessionResponse =
        serde_json::from_value(js).expect("official decodes our close response");
}

#[test]
fn test_resume_session_roundtrip() {
    let official = serde_json::json!({ "sessionId": "sess-1", "cwd": "/workspace" });
    let ours: OurResumeSessionRequest =
        serde_json::from_value(official.clone()).expect("ours decodes official resume");
    assert_eq!(ours.session_id, "sess-1");
    assert_eq!(ours.cwd, "/workspace");
    let _official: acp::ResumeSessionRequest =
        serde_json::from_value(official).expect("official decodes resume");

    let js = serde_json::to_value(&ours).expect("ours serialize");
    let _official: acp::ResumeSessionRequest =
        serde_json::from_value(js).expect("official decodes our resume");
}

#[test]
fn test_authenticate_roundtrip() {
    let official = serde_json::json!({ "methodId": "oauth" });
    let ours: OurAuthenticateRequest =
        serde_json::from_value(official.clone()).expect("ours decodes official authenticate");
    assert_eq!(ours.method_id, "oauth");
    let _official: acp::AuthenticateRequest =
        serde_json::from_value(official).expect("official decodes authenticate");

    let js = serde_json::to_value(&ours).expect("ours serialize");
    let _official: acp::AuthenticateRequest =
        serde_json::from_value(js).expect("official decodes our authenticate");
}

#[test]
fn test_logout_roundtrip() {
    let official = serde_json::json!({});
    let _ours: OurLogoutRequest =
        serde_json::from_value(official.clone()).expect("ours decodes official logout");
    let _official: acp::LogoutRequest =
        serde_json::from_value(official).expect("official decodes logout");

    let ours = OurLogoutRequest::default();
    let js = serde_json::to_value(&ours).expect("ours serialize");
    let _official: acp::LogoutRequest =
        serde_json::from_value(js).expect("official decodes our logout");
}

#[test]
fn test_form_decodes_as_acp() {
    let field = OurElicitationField::choice(
        "Storage".to_string(),
        "Which database?".to_string(),
        vec![OurElicitationChoice {
            value: "sqlite".to_string(),
            title: "sqlite".to_string(),
            description: None,
        }],
    );
    let schema = OurElicitationSchema::new().field("Which database?".to_string(), field);
    let request = OurElicitationCreateRequest::new(
        "s1".to_string(),
        "Answer the agent's questions.".to_string(),
        schema,
    );
    let js = serde_json::to_value(&request).expect("ours serialize");
    let official: AcpElicitationRequest =
        serde_json::from_value(js).expect("official decodes our form");
    assert_eq!(official.message, "Answer the agent's questions.");
    let AcpElicitationMode::Form(form) = official.mode else {
        panic!("expected form mode");
    };
    let AcpElicitationScope::Session(session) = form.scope else {
        panic!("expected session scope");
    };
    assert_eq!(session.session_id.0.as_ref(), "s1");
}

#[test]
fn test_acp_answer_decodes() {
    let mut content = BTreeMap::new();
    content.insert(
        "Which database?".to_string(),
        AcpElicitationContent::String("sqlite".to_string()),
    );
    let response = AcpElicitationResponse::new(AcpElicitationAction::Accept(
        AcpElicitationAccept::new().content(Some(content)),
    ));
    let js = serde_json::to_value(&response).expect("official serialize");
    let ours: OurElicitationAction =
        serde_json::from_value(js).expect("ours decodes the official answer");
    match ours {
        OurElicitationAction::Accept { content } => {
            let content = content.expect("accept carries content");
            assert_eq!(content["Which database?"], "sqlite");
        }
        other => panic!("expected accept, got {other:?}"),
    }
}

#[test]
fn test_capability_forms_cross() {
    let official = serde_json::json!({ "elicitation": { "form": {} } });
    let ours: OurClientCapabilities =
        serde_json::from_value(official).expect("ours decodes the official capability");
    assert!(
        ours.elicitation
            .as_ref()
            .and_then(|caps| caps.form.as_ref())
            .is_some()
    );

    let null: OurClientCapabilities = serde_json::from_value(serde_json::json!({
        "elicitation": null
    }))
    .expect("a null capability decodes as absent");
    assert!(null.elicitation.is_none());
}

#[test]
fn test_multi_form_decodes() {
    let choices = vec![
        OurElicitationChoice {
            value: "sqlite".to_string(),
            title: "sqlite".to_string(),
            description: None,
        },
        OurElicitationChoice {
            value: "postgres".to_string(),
            title: "postgres".to_string(),
            description: None,
        },
    ];
    let field = OurElicitationField::multi("Engines".to_string(), "Which?".to_string(), choices);
    let schema = OurElicitationSchema::new().field("Which?".to_string(), field);
    let request =
        OurElicitationCreateRequest::new("s1".to_string(), "Pick engines.".to_string(), schema);
    let js = serde_json::to_value(&request).expect("ours serialize");
    let official: AcpElicitationRequest =
        serde_json::from_value(js).expect("official decodes our multi form");
    let AcpElicitationMode::Form(form) = official.mode else {
        panic!("expected form mode");
    };
    let AcpPropertySchema::Array(array) = &form.requested_schema.properties["Which?"] else {
        panic!("expected array field");
    };
    let AcpMultiSelectItems::Titled(items) = &array.items else {
        panic!("expected titled items");
    };
    assert_eq!(items.options.len(), 2);
}
