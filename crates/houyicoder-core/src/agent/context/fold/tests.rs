//! Folded argument shapes for the model request.

use super::*;

/// A folded object keeps short fields and folds long strings, and a scalar
/// input becomes one hint field.
#[test]
fn test_folded_args_shape() {
    let input = serde_json::json!({
        "path": "a.rs",
        "old_string": "x".repeat(400),
    });
    let folded = folded_args("call-9", 500, &input);
    assert_eq!(folded["path"], "a.rs");
    assert!(
        folded["old_string"]
            .as_str()
            .is_some_and(|s| s.contains("call-9"))
    );
    assert!(folded.get("folded").is_none());
    let scalar = folded_args("call-9", 32, &serde_json::json!("plain text"));
    let object = scalar.as_object().expect("a hint object");
    assert_eq!(object.len(), 1, "one hint field: {scalar}");
    assert!(
        scalar["hint"]
            .as_str()
            .is_some_and(|s| s.contains("32 bytes") && s.contains("call-9"))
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
    let folded = folded_args("call-7", 2_000, &input);
    assert_eq!(folded["path"], "a.rs");
    let edits = folded["edits"].as_array().expect("edits stay an array");
    assert_eq!(edits.len(), 1);
    assert!(
        edits[0]["old_string"]
            .as_str()
            .is_some_and(|s| s.starts_with("[folded ") && s.contains("call-7")),
        "the long edit string becomes a note: {}",
        edits[0]
    );
    assert!(edits[0]["new_string"].is_string());
}
