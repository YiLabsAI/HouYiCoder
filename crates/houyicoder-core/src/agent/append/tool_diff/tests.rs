use super::{TOOL_DIFF_KEY, split_tool_diff};
use crate::agent::append::ISOLATE_LARGE_OUTPUT_BYTES;
use serde_json::json;

#[test]
fn test_diff_split_from_output() {
    // A write tool reports its change under the private key; the model body
    // keeps the path and counts, the diff carries the full text.
    let output = json!({
        "path": "a.rs",
        "bytes": 3,
        "_diff": { "path": "a.rs", "old_text": "old", "new_text": "new" },
    });
    let (body, diff) = split_tool_diff(output);
    assert!(body.get(TOOL_DIFF_KEY).is_none(), "the key is stripped");
    assert_eq!(body["path"], "a.rs");
    let diff = diff.expect("the diff is lifted");
    assert_eq!(diff.path, "a.rs");
    assert_eq!(diff.old_text.as_deref(), Some("old"));
    assert_eq!(diff.new_text, "new");
}

#[test]
fn test_output_without_diff() {
    // An output with no private key passes through unchanged.
    let output = json!({"stdout": "ok"});
    let (body, diff) = split_tool_diff(output.clone());
    assert_eq!(body, output);
    assert!(diff.is_none());
}

#[test]
fn test_diff_over_budget_dropped() {
    // A diff past the isolation budget is dropped whole, not truncated, so the
    // stored event stays bounded and no client is shown a wrong change. The
    // body still comes back with the key stripped.
    let big = "x".repeat(ISOLATE_LARGE_OUTPUT_BYTES + 1);
    let output = json!({
        "path": "a.rs",
        "bytes": 1,
        "_diff": { "path": "a.rs", "old_text": null, "new_text": big },
    });
    let (body, diff) = split_tool_diff(output);
    assert!(
        body.get(TOOL_DIFF_KEY).is_none(),
        "the key is still stripped"
    );
    assert!(diff.is_none(), "an over-budget diff is dropped whole");
}

#[test]
fn test_diff_at_budget_kept() {
    // The cap is inclusive: a diff whose stored bytes total exactly the budget
    // is kept. Pins the boundary so a move to a strict comparison, which would
    // drop a full-budget diff, reddens this test.
    let path = "a.rs";
    let new_text = "x".repeat(ISOLATE_LARGE_OUTPUT_BYTES - path.len());
    let output = json!({
        "path": path,
        "bytes": 1,
        "_diff": { "path": path, "old_text": null, "new_text": new_text },
    });
    let (_body, diff) = split_tool_diff(output);
    assert!(diff.is_some(), "a diff at exactly the budget is kept");
}
