//! Tests for the status snapshot's shape on the way in.

use super::*;

/// A snapshot payload that carries no key for the per-model provenance field
/// reads as all-unreported, so the Usage tab claims no share over a count the
/// endpoints behind that model may never have reported.
#[test]
fn test_legacy_row_unreported() {
    let legacy = r#"{"model":"glm-5.2","inputTokens":1000,"outputTokens":0,
        "cacheReadTokens":0,"cacheWriteTokens":0,"reasoningTokens":0}"#;
    let row: ModelUsageView = serde_json::from_str(legacy).expect("a legacy per-model row");
    assert_eq!(
        row.provenance,
        UsageProvenance::default(),
        "a row with no provenance key reads as all-unreported"
    );
    assert!(!row.provenance.cache_account_complete());
}

/// A snapshot from a server that predates the refusal count still decodes,
/// and the absent count reads as no refusals rather than failing the whole
/// payload. A count the server does send survives the round trip.
#[test]
fn test_refusal_count_backward_compatible() {
    // Drop the key from a current payload: what remains is what a server
    // that predates the count sends.
    let mut payload = serde_json::to_value(StatusSnapshot {
        tool_calls: 3,
        tool_success: 1,
        tool_errors: 1,
        tool_refused: 1,
        ..Default::default()
    })
    .expect("encode");
    let object = payload
        .as_object_mut()
        .expect("a status payload is an object");
    object.remove("toolRefused");
    let legacy: StatusSnapshot = serde_json::from_value(payload).expect("a legacy status payload");
    assert_eq!(legacy.tool_refused, 0, "an absent count means none");
    assert_eq!(legacy.tool_calls, 3, "the rest of the payload decodes");

    let encoded = serde_json::to_string(&StatusSnapshot {
        tool_refused: 1,
        ..Default::default()
    })
    .expect("encode");
    let round_trip: StatusSnapshot = serde_json::from_str(&encoded).expect("decode");
    assert_eq!(round_trip.tool_refused, 1);
}

/// A snapshot from a server that predates compaction headroom still decodes:
/// the absent budget reads as zero, the absent source as none, and automatic
/// compaction as disabled. A payload with no source also omits the key.
#[test]
fn test_occupancy_fields_backward_compatible() {
    let mut payload = serde_json::to_value(StatusSnapshot {
        context_used_tokens: Some(1_200),
        context_budget_tokens: 320_000,
        context_source: Some(OccupancySource::Measured),
        auto_compact_enabled: true,
        ..Default::default()
    })
    .expect("encode");
    let object = payload
        .as_object_mut()
        .expect("a status payload is an object");
    for key in ["contextBudgetTokens", "contextSource", "autoCompactEnabled"] {
        object.remove(key);
    }
    let legacy: StatusSnapshot = serde_json::from_value(payload).expect("a legacy status payload");
    assert_eq!(legacy.context_budget_tokens, 0, "no budget means zero");
    assert_eq!(legacy.context_source, None, "no source means none");
    assert!(!legacy.auto_compact_enabled, "no flag means disabled");
    assert_eq!(legacy.context_used_tokens, Some(1_200));

    let encoded = serde_json::to_value(StatusSnapshot::default()).expect("encode");
    assert!(
        encoded.get("contextSource").is_none(),
        "an absent source omits the key"
    );
}

/// The sandbox label travels only when a server knows one, and a payload
/// from an older server still decodes with no label supplied.
#[test]
fn test_sandbox_field_optional() {
    let current = StatusSnapshot {
        sandbox: Some("mac-seatbelt".into()),
        ..Default::default()
    };
    let payload = serde_json::to_value(&current).expect("encode");
    assert_eq!(
        payload.get("sandbox").and_then(|v| v.as_str()),
        Some("mac-seatbelt")
    );
    let decoded: StatusSnapshot = serde_json::from_value(payload).expect("decode");
    assert_eq!(decoded.sandbox.as_deref(), Some("mac-seatbelt"));

    let mut legacy = serde_json::to_value(StatusSnapshot::default()).expect("encode");
    legacy
        .as_object_mut()
        .expect("a status payload is an object")
        .remove("sandbox");
    let absent: StatusSnapshot = serde_json::from_value(legacy).expect("decode");
    assert_eq!(absent.sandbox, None);
}

/// The model window is the scale basis whenever it is reported; the
/// compaction budget is only the fallback for a snapshot without a window.
#[test]
fn test_context_basis_prefers_window() {
    let snapshot = StatusSnapshot {
        context_window: 1_000_000,
        context_budget_tokens: 320_000,
        ..Default::default()
    };
    assert_eq!(snapshot.context_basis_tokens(), 1_000_000);
    let fallback = StatusSnapshot {
        context_window: 0,
        context_budget_tokens: 320_000,
        ..Default::default()
    };
    assert_eq!(fallback.context_basis_tokens(), 320_000);
}
