//! Wire-type tests for the logged record: the event shape, the verdict
//! enums, and the serde round-trips that keep an old log readable.

#![cfg(test)]

use super::*;
use crate::hook_types::{HookErrorKind, HookEventKind, HookVerdictKind};
use crate::ids::CheckpointId;
use serde_json::Map;
use serde_json::Value;

fn event(session: SessionId, id: EventId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id,
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

/// A boundary with a duration serializes it; one without omits the key, and
/// an old boundary line carrying no duration still deserializes.
#[test]
fn test_compaction_duration_serde() {
    let timed = SessionEvent::CompactionBoundary {
        checkpoint: CheckpointId::new(),
        pre_tokens: 900,
        post_tokens: 120,
        duration_ms: Some(2500),
    };
    let value = serde_json::to_value(&timed).expect("serialize");
    assert_eq!(value["duration_ms"], 2500);
    let back: SessionEvent = serde_json::from_value(value).expect("round trip");
    assert_eq!(back, timed);

    let untimed = SessionEvent::CompactionBoundary {
        checkpoint: CheckpointId::new(),
        pre_tokens: 900,
        post_tokens: 120,
        duration_ms: None,
    };
    let value = serde_json::to_value(&untimed).expect("serialize");
    assert!(
        value.get("duration_ms").is_none(),
        "no duration key when absent: {value}"
    );
    let mut old = serde_json::to_value(&untimed).expect("serialize");
    old.as_object_mut().expect("object").remove("post_tokens");
    let old: SessionEvent = serde_json::from_value(old).expect("old line reads");
    assert!(matches!(
        old,
        SessionEvent::CompactionBoundary {
            duration_ms: None,
            ..
        }
    ));
}

#[test]
fn test_event_serde_round_trip() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::UserInput { text: "hi".into() },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, e);
    assert!(json.contains("\"type\":\"UserInput\""));
}

#[test]
fn test_subagent_spawn_round_trip() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::SubagentSpawn {
            child_session_id: "child-1".into(),
            subagent_type: "explore".into(),
            prompt_summary: "find the auth module".into(),
            isolation: "worktree".into(),
            policy: "delegate".into(),
            trigger_source: "model:call-1".into(),
            run_in_background: false,
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, e);
    assert!(json.contains("\"type\":\"SubagentSpawn\""));
    assert!(
        json.contains("\"trigger_source\":\"model:call-1\""),
        "trigger_source round-trips so a replay distinguishes the origin: {json}"
    );
}

/// A spawn written before the launch-mode field existed must still deserialize,
/// defaulting to foreground. A replay then treats the child as foreground,
/// which is safe against the spurious-notice bug this field fixes but means an
/// old background orphan whose call is still visible will not be re-notified.
#[test]
fn test_subagent_spawn_old_log() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::SubagentSpawn {
            child_session_id: "child-2".into(),
            subagent_type: "explore".into(),
            prompt_summary: String::new(),
            isolation: String::new(),
            policy: String::new(),
            trigger_source: String::new(),
            run_in_background: true,
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let value = serde_json::from_str::<Value>(&json).expect("parse");
    let mut body = value
        .get("event")
        .and_then(Value::as_object)
        .cloned()
        .expect("event object");
    body.remove("run_in_background");
    let mut wrapped = Map::new();
    if let Value::Object(top) = value {
        for (k, v) in top {
            if k == "event" {
                wrapped.insert("event".into(), Value::Object(body.clone()));
            } else {
                wrapped.insert(k, v);
            }
        }
    }
    let old = serde_json::to_string(&Value::Object(wrapped)).expect("re-serialize");
    let back: SessionLogEntry = serde_json::from_str(&old).expect("old log deserializes");
    match back.event {
        SessionEvent::SubagentSpawn {
            run_in_background, ..
        } => {
            assert!(
                !run_in_background,
                "a spawn without the launch-mode field defaults to foreground"
            );
        }
        other => panic!("expected SubagentSpawn, got {other:?}"),
    }
}

#[test]
fn test_subagent_return_round_trip() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::SubagentReturn {
            child_session_id: "child-1".into(),
            status: "completed".into(),
            summary: "auth lives in crates/api".into(),
            result_ref: "evt-42".into(),
            input_tokens: 800,
            output_tokens: 400,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: true,
            tool_calls: 0,
            tool_failures: 0,
            duration_ms: 0,
            ledger_measured: true,
            orphaned: false,
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, e);
    assert!(json.contains("\"type\":\"SubagentReturn\""));
}

/// A log written before the provenance flags existed must still deserialize
/// (each is #[serde(default)]), degrading the child's cache account to unknown
/// rather than failing or reading its zero cache-read as a reported miss.
/// Strip the three keys and confirm they default to unreported.
#[test]
fn test_subagent_return_old_log() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::SubagentReturn {
            child_session_id: "child-3".into(),
            status: "completed".into(),
            summary: "done".into(),
            result_ref: "child-3".into(),
            input_tokens: 100,
            output_tokens: 20,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: true,
            tool_calls: 0,
            tool_failures: 0,
            duration_ms: 0,
            ledger_measured: true,
            orphaned: false,
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    // Strip the three provenance keys so the JSON looks like a pre-provenance
    // log line.
    let value = serde_json::from_str::<Value>(&json).expect("parse");
    let mut body = value
        .get("event")
        .and_then(Value::as_object)
        .cloned()
        .expect("event object");
    body.remove("input_reported");
    body.remove("cache_read_reported");
    body.remove("cache_write_reported");
    let mut wrapped = Map::new();
    if let Value::Object(top) = value {
        for (k, v) in top {
            if k == "event" {
                wrapped.insert("event".into(), Value::Object(body.clone()));
            } else {
                wrapped.insert(k, v);
            }
        }
    }
    let old = serde_json::to_string(&Value::Object(wrapped)).expect("re-serialize");
    let back: SessionLogEntry = serde_json::from_str(&old).expect("old log deserializes");
    match back.event {
        SessionEvent::SubagentReturn {
            input_tokens,
            input_reported,
            cache_read_reported,
            cache_write_reported,
            ..
        } => {
            assert_eq!(input_tokens, 100, "the token fields survive");
            assert!(
                !input_reported && !cache_read_reported && !cache_write_reported,
                "missing provenance flags default to unreported"
            );
        }
        other => panic!("expected SubagentReturn, got {other:?}"),
    }
}

/// A return written before the ledger flags existed carried figures its writer
/// measured, so an absent flag must read as measured: defaulting it to unmeasured
/// would strip every old session's child tool counts from its header.
#[test]
fn test_return_old_log_measured() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::SubagentReturn {
            child_session_id: "child-4".into(),
            status: "completed".into(),
            summary: "done".into(),
            result_ref: "child-4".into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: false,
            cache_read_reported: false,
            cache_write_reported: false,
            tool_calls: 7,
            tool_failures: 2,
            duration_ms: 500,
            ledger_measured: true,
            orphaned: false,
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let value = serde_json::from_str::<Value>(&json).expect("parse");
    let mut wrapped = Map::new();
    if let Value::Object(top) = value {
        for (k, v) in top {
            if k == "event" {
                let mut body = v.as_object().cloned().expect("event object");
                body.remove("ledger_measured");
                body.remove("orphaned");
                wrapped.insert("event".into(), Value::Object(body));
            } else {
                wrapped.insert(k, v);
            }
        }
    }
    let old = serde_json::to_string(&Value::Object(wrapped)).expect("re-serialize");
    let back: SessionLogEntry = serde_json::from_str(&old).expect("old log deserializes");
    match back.event {
        SessionEvent::SubagentReturn {
            tool_calls,
            tool_failures,
            ledger_measured,
            orphaned,
            ..
        } => {
            assert_eq!(tool_calls, 7, "the measured figures survive");
            assert_eq!(tool_failures, 2);
            assert!(
                ledger_measured,
                "an absent measured flag reads as measured, not unknown"
            );
            assert!(!orphaned, "only a restart scan writes an orphan return");
        }
        other => panic!("expected SubagentReturn, got {other:?}"),
    }
}

/// Returns written with watchdog and cost-model metrics round-trip cleanly,
/// while logs serialized before those fields existed deserialize with None.
#[test]
fn test_return_watchdog_metrics_roundtrip() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::SubagentReturn {
            child_session_id: "child-5".into(),
            status: "timed_out".into(),
            summary: "partial".into(),
            result_ref: "child-5".into(),
            input_tokens: 1000,
            output_tokens: 100,
            cache_read_input_tokens: 800,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: true,
            tool_calls: 2,
            tool_failures: 0,
            duration_ms: 1500,
            ledger_measured: true,
            orphaned: false,
            cut_axis: Some("tool_quiet".into()),
            soft_wrapped: Some(true),
            wrap_rescued: Some(true),
            effective_tokens: Some(780),
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let back: SessionLogEntry = serde_json::from_str(&json).expect("round-trip");
    assert_eq!(back, e);

    let mut value = serde_json::from_str::<Value>(&json).expect("parse");
    let body = value
        .get_mut("event")
        .and_then(Value::as_object_mut)
        .expect("event object");
    body.remove("cut_axis");
    body.remove("soft_wrapped");
    body.remove("wrap_rescued");
    body.remove("effective_tokens");
    let old = serde_json::to_string(&value).expect("serialize old");
    let back_old: SessionLogEntry = serde_json::from_str(&old).expect("old deserializes");
    assert!(matches!(
        back_old.event,
        SessionEvent::SubagentReturn {
            cut_axis: None,
            soft_wrapped: None,
            wrap_rescued: None,
            effective_tokens: None,
            ..
        }
    ));
}

#[test]
fn test_notification_round_trip() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::NotificationInjected {
            child_session_id: "child-1".into(),
            turn: 3,
            order: 1,
            topic: "task.child-1.completed".into(),
            summary: "Subagent explore completed: found auth".into(),
            capture: Some(serde_json::json!({"block_ref": "blk-1"})),
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, e);
    assert!(json.contains("\"type\":\"NotificationInjected\""));
    assert!(
        json.contains("Subagent explore completed: found auth"),
        "summary round-trips: {json}"
    );
}

/// An older log written before the summary field existed must still
/// deserialize (the field is #[serde(default)]) so a version bump does not
/// brick prior sessions. Build a real event's JSON, strip the summary key,
/// and confirm the missing field defaults to empty rather than failing.
#[test]
fn test_notification_old_log_deserializes() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::NotificationInjected {
            child_session_id: "child-2".into(),
            turn: 1,
            order: 0,
            topic: "completion".into(),
            summary: "to be stripped".into(),
            capture: None,
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    // Strip the summary field so the JSON looks like a pre-summary log line.
    let value = serde_json::from_str::<Value>(&json).expect("parse");
    let kind = value
        .get("event")
        .and_then(Value::as_object)
        .expect("event object");
    let mut kind_obj = kind.clone();
    kind_obj.remove("summary");
    let mut wrapped = Map::new();
    if let Value::Object(top) = value {
        for (k, v) in top {
            if k == "event" {
                wrapped.insert("event".into(), Value::Object(kind_obj.clone()));
            } else {
                wrapped.insert(k, v);
            }
        }
    }
    let old = serde_json::to_string(&Value::Object(wrapped)).expect("re-serialize");
    let back: SessionLogEntry = serde_json::from_str(&old).expect("old log deserializes");
    match back.event {
        SessionEvent::NotificationInjected {
            child_session_id,
            summary,
            turn,
            capture,
            ..
        } => {
            assert_eq!(child_session_id, "child-2");
            assert_eq!(turn, 1);
            assert!(summary.is_empty(), "missing summary defaults to empty");
            assert!(capture.is_none(), "missing capture defaults to none");
        }
        other => panic!("expected NotificationInjected, got {other:?}"),
    }
}

#[test]
fn test_session_id_round_trips() {
    // A freshly minted SessionId serializes as a hyphenated UUID and
    // parses back to the same value, so a round trip is lossless.
    let s = SessionId::new();
    let display = s.to_string();
    assert!(
        display.len() == 36 && display.matches('-').count() == 4,
        "session id should be a hyphenated UUID, got {display}",
    );
    assert_eq!(SessionId::from_display_string(&display), Some(s));
}

#[test]
fn test_session_id_accepts_ulid() {
    // A pre-change export carries ULID session ids in each event.
    // Deserialize must accept the legacy form so an old session log
    // resumes after the sid-format change; the ULID's 128 bits become
    // the Uuid's bits (value identity, not string identity).
    let legacy = "01KZ5RDH4DG6YV0EDBX1KSKTRA";
    let parsed = SessionId::from_display_string(legacy);
    assert!(parsed.is_some(), "legacy ULID should parse: {legacy}");
    let sid = parsed.unwrap();
    // Serialize is forward-only (hyphenated UUID), so the string form
    // changes on reserialize -- the value is preserved, the costume is not.
    assert_ne!(sid.to_string(), legacy);
    // The same 128 bits: round-trip the reserialized form back.
    assert_eq!(SessionId::from_display_string(&sid.to_string()), Some(sid));
    // Tolerant via the Deserialize impl too (the path export import takes).
    let json = format!("\"{legacy}\"");
    let de: SessionId = serde_json::from_str(&json).expect("deserialize legacy ULID");
    assert_eq!(de, sid);
}

#[test]
fn test_session_id_rejects_garbage() {
    assert!(SessionId::from_display_string("not-a-session-id").is_none());
}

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

#[test]
fn test_truncation_signal_round_trips() {
    for signal in [
        TruncationSignal::ServerUsageNearCap,
        TruncationSignal::SelfCountNearCap,
        TruncationSignal::UnclosedCodeBlock,
        TruncationSignal::None,
    ] {
        let json = serde_json::to_string(&signal).expect("serialize");
        let back: TruncationSignal = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, signal);
    }
}

#[test]
fn test_verdict_preserves_raw_dialect() {
    // The raw finish_reason and the normalized reason must both survive a
    // serde cycle as distinct values: the raw carries the provider dialect
    // (max_tokens) while the normalized carries the flattened form (length)
    // the drive loop keys on. If the raw is lost, trajectory analysis
    // cannot tell which gateway spelling triggered the cut.
    let verdict = SessionEvent::TruncationVerdict {
        raw_finish_reason: Some("max_tokens".into()),
        normalized_reason: Some("length".into()),
        signal: TruncationSignal::ServerUsageNearCap,
        server_output_tokens: 8_000,
        self_count_output_tokens: 0,
        max_output_tokens: 8_000,
        recovery_attempts: 2,
        recovery_fired: false,
    };
    let e = event(SessionId::new(), EventId::new(), verdict);
    let json = serde_json::to_string(&e).expect("serialize");
    assert!(json.contains("\"raw_finish_reason\":\"max_tokens\""));
    assert!(json.contains("\"normalized_reason\":\"length\""));
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, e);
    // Distinguish the two: raw is the provider dialect, normalized is the
    // flattened form. They must not collapse into one field.
    if let SessionEvent::TruncationVerdict {
        raw_finish_reason,
        normalized_reason,
        ..
    } = back.event
    {
        assert_eq!(raw_finish_reason.as_deref(), Some("max_tokens"));
        assert_eq!(normalized_reason.as_deref(), Some("length"));
        assert_ne!(raw_finish_reason, normalized_reason);
    } else {
        panic!("expected TruncationVerdict");
    }
}

#[test]
fn test_timing_and_clear_events() {
    let s = SessionId::new();
    let timing = SessionEvent::ModelStepTiming {
        turn: 1,
        step: 0,
        total_ms: 1250,
        ttft_ms: Some(350),
        decode_ms: Some(900),
        reasoning_ms: Some(400),
        response_ms: Some(500),
        prepare_ms: Some(12),
        headers_ms: Some(80),
        request_bytes: Some(4096),
    };
    let e1 = event(s, EventId::new(), timing);
    let json1 = serde_json::to_string(&e1).expect("serialize");
    assert!(json1.contains("\"type\":\"ModelStepTiming\""));
    assert!(json1.contains("\"ttft_ms\":350"));
    assert!(json1.contains("\"reasoning_ms\":400"));
    let back1: SessionLogEntry = serde_json::from_str(&json1).expect("deserialize");
    assert_eq!(back1, e1);

    let cleared = SessionEvent::ContextCleared { prior_turn: 2 };
    let e2 = event(s, EventId::new(), cleared);
    let json2 = serde_json::to_string(&e2).expect("serialize");
    assert!(json2.contains("\"type\":\"ContextCleared\""));
    assert!(json2.contains("\"prior_turn\":2"));
    let back2: SessionLogEntry = serde_json::from_str(&json2).expect("deserialize");
    assert_eq!(back2, e2);
}

/// A timing record written before the request-side fields existed still
/// deserializes: each reads as unknown, never as a measured zero.
#[test]
fn test_timing_legacy_reads_unknown() {
    let s = SessionId::new();
    let e = event(
        s,
        EventId::new(),
        SessionEvent::ModelStepTiming {
            turn: 1,
            step: 0,
            total_ms: 1_000,
            ttft_ms: Some(200),
            decode_ms: Some(800),
            reasoning_ms: None,
            response_ms: None,
            prepare_ms: Some(12),
            headers_ms: Some(80),
            request_bytes: Some(4_096),
        },
    );
    let json = serde_json::to_string(&e).expect("serialize");
    let legacy = json
        .replace(r#","prepare_ms":12"#, "")
        .replace(r#","headers_ms":80"#, "")
        .replace(r#","request_bytes":4096"#, "");
    assert!(!legacy.contains("prepare_ms"), "field stripped: {legacy}");
    let back: SessionLogEntry = serde_json::from_str(&legacy).expect("deserialize");
    let SessionEvent::ModelStepTiming {
        prepare_ms,
        headers_ms,
        request_bytes,
        ..
    } = back.event
    else {
        panic!("expected ModelStepTiming");
    };
    assert_eq!(
        (prepare_ms, headers_ms, request_bytes),
        (None, None, None),
        "an old record leaves the request-side figures unknown"
    );
}

#[test]
fn test_recap_round_trips() {
    let s = SessionId::new();
    let last_user = EventId::new();
    let as_of = EventId::new();
    let recap = SessionEvent::AwayRecap {
        text: "Building the recap path. Next: wire the focus report.".into(),
        last_user_event: last_user,
        as_of_event: as_of,
        source: RecapSource::Away,
        model: "fast-1".into(),
        usage: Some(RecapUsage {
            input_tokens: Some(1200),
            output_tokens: Some(64),
            cache_read_input_tokens: None,
            cache_write_input_tokens: Some(0),
            duration_ms: Some(850),
        }),
    };
    let entry = event(s, EventId::new(), recap);
    let json = serde_json::to_string(&entry).expect("serialize");
    assert!(json.contains("\"type\":\"AwayRecap\""));
    assert!(
        json.contains(&format!("\"last_user_event\":\"{last_user}\"")),
        "the dedup key survives so a replay can tell repeated work apart: {json}"
    );
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, entry);
}

#[test]
fn test_recap_omits_unknown_usage() {
    let s = SessionId::new();
    let entry = event(
        s,
        EventId::new(),
        SessionEvent::AwayRecap {
            text: "one line".into(),
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Resume,
            model: "fast-1".into(),
            usage: None,
        },
    );
    let json = serde_json::to_string(&entry).expect("serialize");
    assert!(
        !json.contains("\"usage\""),
        "an unknown cost is written as no key, not as zeros: {json}"
    );
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, entry);
}

/// An endpoint may report the output count and no input count. The figures it
/// did report survive and the ones it did not are written as no key, so a
/// reader never mistakes an unreported count for a measured zero.
#[test]
fn test_recap_usage_omits_unknown() {
    let s = SessionId::new();
    let entry = event(
        s,
        EventId::new(),
        SessionEvent::AwayRecap {
            text: "one line".into(),
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "fast-1".into(),
            usage: Some(RecapUsage {
                input_tokens: None,
                output_tokens: Some(64),
                cache_read_input_tokens: None,
                cache_write_input_tokens: None,
                duration_ms: Some(850),
            }),
        },
    );
    let json = serde_json::to_string(&entry).expect("serialize");
    assert!(json.contains("\"output_tokens\":64"), "{json}");
    for absent in [
        "\"input_tokens\"",
        "\"cache_read_input_tokens\"",
        "\"cache_write_input_tokens\"",
    ] {
        assert!(
            !json.contains(absent),
            "{absent} was not reported and must not appear: {json}"
        );
    }
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, entry);
}

#[test]
fn test_recap_attempt_round_trips() {
    let s = SessionId::new();
    let entry = event(
        s,
        EventId::new(),
        SessionEvent::RecapAttempt {
            last_user_event: EventId::new(),
            as_of_event: EventId::new(),
            source: RecapSource::Away,
            model: "fast-1".into(),
        },
    );
    let json = serde_json::to_string(&entry).expect("serialize");
    assert!(json.contains("\"type\":\"RecapAttempt\""));
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, entry);
}

/// A source a newer build adds must not end the read of a recap: the text is
/// still displayable, so the unknown value reads as Unknown rather than
/// failing the whole record.
#[test]
fn test_future_source_decodes() {
    let s = SessionId::new();
    let json = format!(
        r#"{{"id":"{}","session":"{}","ts":3,"prev_hash":null,"event":{{"type":"AwayRecap","text":"t","last_user_event":"{}","as_of_event":"{}","source":"Scheduled","model":"m"}}}}"#,
        EventId::new(),
        s,
        EventId::new(),
        EventId::new(),
    );
    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    match back.event {
        SessionEvent::AwayRecap { source, text, .. } => {
            assert_eq!(source, RecapSource::Unknown);
            assert_eq!(text, "t");
        }
        other => panic!("a recap event: {other:?}"),
    }
}

/// An entry whose spans were never recorded carries neither key, and reads back
/// with both unknown: an absent figure is not a zero, and a reader that
/// defaulted them to zero would report a model that thought for no time.
#[test]
fn test_timing_spans_absent_unknown() {
    let s = SessionId::new();
    let event = event(
        s,
        EventId::new(),
        SessionEvent::ModelStepTiming {
            turn: 1,
            step: 0,
            total_ms: 1250,
            ttft_ms: Some(350),
            decode_ms: Some(900),
            reasoning_ms: None,
            response_ms: None,
            prepare_ms: None,
            headers_ms: None,
            request_bytes: None,
        },
    );
    let json = serde_json::to_string(&event).expect("serialize");
    assert!(
        !json.contains("reasoning_ms") && !json.contains("response_ms"),
        "an unknown span is written as no key at all: {json}"
    );

    let back: SessionLogEntry = serde_json::from_str(&json).expect("deserialize");
    match back.event {
        SessionEvent::ModelStepTiming {
            reasoning_ms,
            response_ms,
            ..
        } => {
            assert_eq!(reasoning_ms, None, "no reasoning span was recorded");
            assert_eq!(response_ms, None, "and no reply span either");
        }
        other => panic!("a timing event: {other:?}"),
    }
}

/// A tool result carries the wall-clock start of its execution when the
/// runtime recorded one, omits the key otherwise, and an older log without
/// the key still reads back as no start rather than failing.
#[test]
fn test_tool_start_round_trip() {
    let s = SessionId::new();
    let timed = event(
        s,
        EventId::new(),
        SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: serde_json::json!("ok"),
            duration_ms: 50,
            started_at_ms: Some(1_700_000_000_000),
            diff: None,
        },
    );
    let json = serde_json::to_string(&timed).expect("serialize");
    assert!(json.contains("\"started_at_ms\":1700000000000"));
    let back: SessionLogEntry = serde_json::from_str(&json).expect("round trip");
    assert_eq!(back.event, timed.event);

    let mut value = serde_json::to_value(&timed).expect("to value");
    let object = value
        .get_mut("event")
        .and_then(Value::as_object_mut)
        .expect("event object");
    object.remove("started_at_ms");
    let old: SessionLogEntry = serde_json::from_value(value).expect("old log deserializes");
    match old.event {
        SessionEvent::ToolResult { started_at_ms, .. } => assert_eq!(started_at_ms, None),
        other => panic!("a tool result: {other:?}"),
    }
    let untimed = SessionEvent::tool_result("c1", serde_json::json!("ok"));
    let value = serde_json::to_value(&untimed).expect("serialize");
    assert!(value.get("started_at_ms").is_none(), "no key when unset");
}

/// Older recall records deserialize without an origin; a failure recall
/// keeps its origin through a round trip.
#[test]
fn test_recall_origin_roundtrip() {
    let legacy = r#"{"type":"MemoryRecall","text":"m","keys":["a"],"bytes":1}"#;
    let event: SessionEvent = serde_json::from_str(legacy).expect("legacy recall");
    assert!(matches!(
        event,
        SessionEvent::MemoryRecall { origin: None, .. }
    ));
    let failure = SessionEvent::MemoryRecall {
        text: "m".into(),
        keys: vec!["a".into()],
        bytes: 1,
        duration_ms: Some(1),
        origin: Some(MemoryRecallOrigin::Failure),
    };
    let encoded = serde_json::to_string(&failure).expect("encode");
    assert!(encoded.contains("\"origin\":\"failure\""), "{encoded}");
    let decoded: SessionEvent = serde_json::from_str(&encoded).expect("decode");
    assert_eq!(decoded, failure);
}

mod cas;
mod turn_usage;
