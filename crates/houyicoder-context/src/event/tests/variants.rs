//! Round-trip coverage for event variants whose payloads carry nested
//! values, plus the forward-compatible reads of older wire shapes.

use super::*;

#[test]
#[expect(clippy::too_many_lines, reason = "long by design, kept whole")]
fn test_event_variants_round_trip() {
    // The event variants whose payloads carry nested values (Value,
    // CheckpointId, vectors) must survive a serde cycle through the
    // internally-tagged enum.
    let s = SessionId::new();
    let call_id = "toolu_01call";
    let cp = CheckpointId::new();
    let cases = vec![
        event(
            s,
            EventId::new(),
            SessionEvent::AssistantMessage {
                text: "hi".into(),
                thinking: None,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::AssistantTextDelta { text: "hel".into() },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::ToolCall {
                call_id: call_id.to_string(),
                tool: "edit".into(),
                input: serde_json::json!({"path": "x.rs", "line": 3}),
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::ToolResult {
                call_id: call_id.to_string(),
                output: serde_json::json!(["ok", 42]),
                duration_ms: 0,
                started_at_ms: None,
                diff: None,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::Reasoning {
                text: "thinking".into(),
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::CompactionBoundary {
                checkpoint: cp,
                pre_tokens: 0,
                post_tokens: 0,
                duration_ms: None,
                origin: None,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::Summary {
                text: "head summarized".into(),
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::PermissionDecision {
                call_id: call_id.to_string(),
                tool: "bash".into(),
                verdict: PermissionVerdict::Approved,
                scope: "once".into(),
                validator: None,
                reason: None,
                tier: None,
                resolution: None,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::TruncationVerdict {
                raw_finish_reason: Some("max_tokens".into()),
                normalized_reason: Some("length".into()),
                signal: TruncationSignal::ServerUsageNearCap,
                server_output_tokens: 8_000,
                self_count_output_tokens: 7_950,
                max_output_tokens: 8_000,
                recovery_attempts: 1,
                recovery_fired: true,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::TurnUsage {
                turn: 3,
                call_in_turn: 2,
                input_tokens: 1000,
                output_tokens: 500,
                cache_read_input_tokens: 800,
                cache_write_input_tokens: 50,
                reasoning_tokens: 100,
                model: "test".into(),
                recovery: true,
                effort: Some("high".into()),
                input_reported: true,
                cache_read_reported: true,
                cache_write_reported: false,
                cas_recorded: false,
                compaction: false,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::HookSignal {
                event: HookEventKind::PreToolUse,
                verdict: HookVerdictKind::Deny,
                error: Some(HookErrorKind::Timeout),
                reason: "off-limits".into(),
                hook_name: "deny-bash".into(),
                tool_name: Some("bash".into()),
                triggered_event: None,
                turn: Some(3),
                call_in_turn: Some(2),
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::SkillListing {
                text: "- commit: commit changes".into(),
                bytes: 26,
                content_hash: 0xdeadbeef,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::RunCompleted {
                ms: Some(620),
                outcome: Some(RunCompletionStatus::Completed),
                reasoning_ms: Some(410),
                completed_at_ms: Some(1_700_000_000_000),
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::RunCompleted {
                ms: None,
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
        event(
            s,
            EventId::new(),
            SessionEvent::CacheDecisions {
                decisions: vec![CachedBlockDecision {
                    block_ref: "abc123".into(),
                    decision: "materialize".into(),
                }],
                model: "test-model".into(),
            },
        ),
    ];
    for e in &cases {
        let json = serde_json::to_string(e).expect("serialize");
        let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, *e);
    }
    // CacheDecisions carries a nested vector of decision records.
    let decisions = cases
        .iter()
        .find(|e| matches!(e.event, SessionEvent::CacheDecisions { .. }))
        .expect("the decision map case is present");
    let json = serde_json::to_string(decisions).expect("serialize");
    assert!(json.contains("\"block_ref\""));
    assert!(json.contains("\"materialize\""));
    // CompactionBoundary carries the nested CheckpointId — verify it.
    let json = serde_json::to_string(&cases[5]).unwrap();
    assert!(json.contains("\"checkpoint\""));
    let back: SessionLogEntry = serde_json::from_str(&json).unwrap();
    assert_eq!(back, cases[5]);
    // SkillListing's content_hash is on the wire, and an old-log JSON
    // missing the field deserializes to 0 (forward compat for logs written
    // before the field existed).
    let sl = cases
        .iter()
        .find(|e| matches!(e.event, SessionEvent::SkillListing { .. }))
        .expect("SkillListing case present");
    let sl_json = serde_json::to_string(sl).unwrap();
    assert!(
        sl_json.contains("\"content_hash\""),
        "hash on the wire: {sl_json}"
    );
    let mut v: Value = serde_json::from_str(&sl_json).unwrap();
    if let Some(Value::Object(kind_map)) = v.get_mut("event") {
        kind_map.remove("content_hash");
    }
    let legacy: SessionLogEntry = serde_json::from_value(v).expect("legacy deserialize");
    match legacy.event {
        SessionEvent::SkillListing {
            content_hash: 0, ..
        } => {}
        other => panic!("expected legacy SkillListing with hash 0, got {other:?}"),
    }
    // A turn whose loop was never measured records no duration, and a record
    // written before the field existed carries it in the stored form alone.
    // Both read as unknown, never as a turn that took no time.
    let untimed = cases
        .iter()
        .find(|e| matches!(e.event, SessionEvent::RunCompleted { ms: None, .. }))
        .expect("unmeasured record case present");
    let json = serde_json::to_string(untimed).unwrap();
    assert!(
        json.contains("\"RunCompleted\""),
        "named in the stored form: {json}"
    );
    let mut v: Value = serde_json::from_str(&json).unwrap();
    if let Some(Value::Object(fields)) = v.get_mut("event") {
        fields.remove("ms");
    }
    let older: SessionLogEntry = serde_json::from_value(v).expect("legacy deserialize");
    match older.event {
        SessionEvent::RunCompleted { ms: None, .. } => {}
        other => panic!("expected RunCompleted with no duration, got {other:?}"),
    }
    // A line written while the field was still named secs. The stored bytes
    // are spelled out rather than edited out of a current serialization, so
    // this decodes an old line and not a mutated new one: a duration under a
    // name this shape does not carry reads as unknown, losing the label
    // rather than printing a figure that means something else now.
    let legacy: SessionEvent =
        serde_json::from_str(r#"{"type":"RunCompleted","secs":7}"#).expect("an old line decodes");
    match legacy {
        SessionEvent::RunCompleted { ms: None, .. } => {}
        other => panic!("expected a duration under the old name to read as unknown, got {other:?}"),
    }
}
