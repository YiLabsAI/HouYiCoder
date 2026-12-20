//! Folded argument shapes for the model request.

use super::*;

/// A folded user input keeps both edges, names its event, and says how to
/// page the full text back through conversation_search.
#[test]
fn test_user_input_fold() {
    let text = format!(
        "HEAD_MARKER{}MIDDLE{}TAIL_MARKER",
        "a".repeat(1_000),
        "b".repeat(1_000)
    );
    let folded = folded_user_input("evt-123", text.len() as u64, &text);
    assert!(
        folded.contains("HEAD_MARKER"),
        "the opening stays: {folded}"
    );
    assert!(
        folded.contains("TAIL_MARKER"),
        "the closing stays: {folded}"
    );
    assert!(!folded.contains("MIDDLE"), "the body is folded: {folded}");
    assert!(
        folded.contains("event_id evt-123"),
        "the recall handle is named: {folded}"
    );
    assert!(
        folded.len() < text.len() / 2,
        "the folded form is much smaller than the input"
    );
}

/// A folded object keeps short fields and folds long strings, and a scalar
/// input becomes one hint field.
#[test]
fn test_folded_args_shape() {
    let input = serde_json::json!({
        "path": "a.rs",
        "old_string": "x".repeat(400),
    });
    let folded = folded_args("evt-9", 500, &input);
    assert_eq!(folded["path"], "a.rs");
    assert!(
        folded["old_string"]
            .as_str()
            .is_some_and(|s| s.contains("event_id evt-9"))
    );
    assert!(folded.get("folded").is_none());
    let scalar = folded_args("evt-9", 32, &serde_json::json!("plain text"));
    let object = scalar.as_object().expect("a hint object");
    assert_eq!(object.len(), 1, "one hint field: {scalar}");
    assert!(
        scalar["hint"]
            .as_str()
            .is_some_and(|s| s.contains("32 bytes") && s.contains("event_id evt-9"))
    );
}

/// A multiedit argument list keeps its array and element shape, folding only
/// the long edit strings so the schema's array type stays valid.
#[test]
fn test_multiedit_keeps_array() {
    let input = serde_json::json!({
        "path": "a.rs",
        "edits": [{
            "old_string": "a".repeat(600),
            "new_string": "b".repeat(600),
        }],
    });
    let folded = folded_args("evt-7", 2_000, &input);
    assert_eq!(folded["path"], "a.rs");
    let edits = folded["edits"].as_array().expect("edits stay an array");
    assert_eq!(edits.len(), 1);
    assert!(
        edits[0]["old_string"]
            .as_str()
            .is_some_and(|s| s.starts_with("[folded ") && s.contains("event_id evt-7")),
        "the long edit string becomes a note: {}",
        edits[0]
    );
    assert!(edits[0]["new_string"].is_string());
}
