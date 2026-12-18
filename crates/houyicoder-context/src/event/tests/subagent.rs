//! Subagent event records: spawn and return round trips and the legacy
//! defaults that keep older logs readable.

use super::*;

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
