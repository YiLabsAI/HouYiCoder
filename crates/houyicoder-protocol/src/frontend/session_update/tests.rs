//! Tests for this module.

use super::*;
use serde_json::Value;

#[test]
fn test_agent_message_round_trips() {
    // Internally tagged by sessionUpdate; the content chunk nests a
    // type-tagged content block. The wire shape is the ACP session/update
    // shape the cross-decode fixture gates.
    let u = SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text {
        text: "hi".into(),
    }));
    let json = serde_json::to_string(&u).expect("serialize");
    assert_eq!(
        json,
        r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}"#
    );
    let back: SessionUpdate = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(back, SessionUpdate::AgentMessageChunk(_)));
}

#[test]
fn test_tool_call_round_trips() {
    // camelCase fields; tool_call_id is a transparent string. The kind
    // and status defaults are skipped when they hold the default so
    // the wire shape matches an emission that omits them.
    let tc = SessionUpdate::ToolCall(
        ToolCall::new("toolu_1", "bash")
            .raw_input(Value::String("ls".into()))
            .status(ToolCallStatus::InProgress),
    );
    let json = serde_json::to_string(&tc).expect("serialize");
    assert!(
        json.contains(r#""toolCallId":"toolu_1""#),
        "camelCase: {json}"
    );
    assert!(json.contains(r#""title":"bash""#), "title: {json}");
    assert!(json.contains(r#""status":"in_progress""#), "status: {json}");
    assert!(json.contains(r#""rawInput":"ls""#), "rawInput: {json}");
    assert!(!json.contains("kind"), "default kind omitted: {json}");
}

#[test]
fn test_tool_call_update_flattens() {
    // The update fields are flattened in: the wire shape is tool_call_id
    // plus the updated fields inlined, not nested under a fields key.
    let upd = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        "toolu_1",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .raw_output(Value::String("ok".into())),
    ));
    let json = serde_json::to_string(&upd).expect("serialize");
    assert!(
        !json.contains(r#""fields""#),
        "fields flattened, not nested: {json}"
    );
    assert!(json.contains(r#""toolCallId":"toolu_1""#), "{json}");
    assert!(json.contains(r#""status":"completed""#), "{json}");
    assert!(json.contains(r#""rawOutput":"ok""#), "{json}");
}

#[test]
fn test_update_duration_on_wire() {
    // The duration rides _meta under the acpx namespace rather than the field
    // root, so a strict client validating the standard field set sees no
    // nonstandard key. It is left out when the host did not time the call, so
    // an untimed call and a timed one are distinguishable on the wire.
    let timed = SessionUpdate::ToolCallUpdate(
        ToolCallUpdate::new("shell-1", ToolCallUpdateFields::new()).duration_ms(1250),
    );
    let json = serde_json::to_string(&timed).expect("serialize");
    assert!(
        json.contains(r#""_meta":{"acpx":{"durationMs":1250}}"#),
        "duration under _meta.acpx: {json}"
    );
    assert!(
        !json.contains(r#""durationMs":1250,"status""#),
        "duration must not sit at the field root: {json}"
    );
    let back: SessionUpdate = serde_json::from_str(&json).expect("deserialize");
    let SessionUpdate::ToolCallUpdate(upd) = back else {
        panic!("expected ToolCallUpdate");
    };
    assert_eq!(upd.recorded_duration_ms(), Some(1250));
    let untimed =
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new("shell-1", ToolCallUpdateFields::new()));
    let json = serde_json::to_string(&untimed).expect("serialize");
    assert!(!json.contains("durationMs"), "{json}");
    assert!(!json.contains("_meta"), "{json}");
}

/// A caller that already parked a non-object under the acpx key must not lose
/// the duration: the builder replaces the stray value with an object rather
/// than dropping the timing silently.
#[test]
fn test_duration_replaces_stray_meta() {
    let mut update = ToolCallUpdate::new("shell-1", ToolCallUpdateFields::new());
    let mut meta = Meta::new();
    meta.insert("acpx".to_string(), Value::String("stray".to_string()));
    update.meta = Some(meta);
    let timed = update.duration_ms(900);
    assert_eq!(timed.recorded_duration_ms(), Some(900));
}

#[test]
fn test_ignores_unknown_fields() {
    // A peer emission carrying _meta / annotations the server does not
    // emit still parses: serde ignores unknown fields, so decode parity
    // holds for the subset we model.
    let json = r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi","annotations":{"priority":"high"},"_meta":{"x":1}}}"#;
    let back: SessionUpdate = serde_json::from_str(json).expect("decode peer shape");
    assert!(matches!(back, SessionUpdate::AgentMessageChunk(_)));
}

#[test]
fn test_chunks_round_trip() {
    for (name, upd) in [
        (
            "user_message_chunk",
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text {
                text: "u".into(),
            })),
        ),
        (
            "agent_thought_chunk",
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(ContentBlock::Text {
                text: "t".into(),
            })),
        ),
    ] {
        let json = serde_json::to_string(&upd).expect("serialize");
        assert!(json.contains(&format!("\"{name}\"")), "{json}");
        let back: SessionUpdate = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(json, serde_json::to_string(&back).unwrap());
    }
}

/// A tool-call update can carry the metadata a host renders: the title, the
/// category, and the files the call touches. Empty fields stay off the wire.
#[test]
fn test_tool_update_carries_metadata() {
    let fields = ToolCallUpdateFields::new()
        .title("Edit src/lib.rs")
        .kind(ToolKind::Edit)
        .locations(vec![ToolCallLocation::new("src/lib.rs")]);
    let json = serde_json::to_value(&fields).expect("serialize");
    assert_eq!(json["title"], "Edit src/lib.rs");
    assert_eq!(json["kind"], "edit");
    assert_eq!(json["locations"][0]["path"], "src/lib.rs");

    let empty = serde_json::to_value(ToolCallUpdateFields::new()).expect("serialize");
    assert!(empty.get("kind").is_none(), "{empty}");
    assert!(empty.get("locations").is_none(), "{empty}");

    let call = ToolCall::new("call-1", "Edit src/lib.rs")
        .kind(ToolKind::Edit)
        .locations(vec![ToolCallLocation::new("src/lib.rs")]);
    let json = serde_json::to_value(&call).expect("serialize");
    assert_eq!(json["kind"], "edit");
    assert_eq!(json["locations"][0]["path"], "src/lib.rs");
}

#[test]
fn test_diff_content_wire_shape() {
    // A file change renders as an inline diff: the tag says diff, the paths
    // and texts are camelCase, and a new file omits the old text.
    let content = ToolCallContent::Diff {
        path: "/abs/a.rs".into(),
        old_text: Some("old".into()),
        new_text: "new".into(),
    };
    let json = serde_json::to_value(&content).expect("serialize");
    assert_eq!(json["type"], "diff");
    assert_eq!(json["path"], "/abs/a.rs");
    assert_eq!(json["oldText"], "old");
    assert_eq!(json["newText"], "new");

    let fresh = ToolCallContent::Diff {
        path: "/abs/new.rs".into(),
        old_text: None,
        new_text: "body".into(),
    };
    let json = serde_json::to_value(&fresh).expect("serialize");
    assert!(
        json.get("oldText").is_none(),
        "a new file omits the old text: {json}"
    );
    let back: ToolCallContent = serde_json::from_value(json).expect("decode");
    assert!(matches!(back, ToolCallContent::Diff { old_text: None, .. }));
}
