//! Schema tests for the checklist result, legacy result compatibility, and
//! status parsing.

use super::*;
use serde_json::json;

#[test]
fn test_legacy_result_parses() {
    let output = json!({
        "todos": [
            { "content": "run tests", "status": "in_progress", "activeForm": "running tests" },
            { "content": "ship", "status": "completed" }
        ],
        "old_todos": [],
        "total": 2,
        "pending": 0,
        "in_progress": 1,
        "completed": 1,
        "cleared": false
    });
    let result: TodoListResult = serde_json::from_value(output).expect("legacy output parses");
    assert_eq!(result.total, 2);
    assert_eq!(result.in_progress, 1);
    assert_eq!(result.completed, 1);
    assert!(!result.cleared);
    assert!(result.checklist.is_empty());
    let entries = result.committed_entries().expect("legacy todos list");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].active_form.as_deref(), Some("running tests"));
    assert_eq!(entries[0].status, TodoStatus::InProgress);
}

#[test]
fn test_legacy_cleared_no_entries() {
    let output = json!({
        "todos": [],
        "old_todos": [
            { "content": "ship", "status": "pending" }
        ],
        "cleared": true
    });
    let result: TodoListResult = serde_json::from_value(output).expect("cleared output parses");
    assert!(result.committed_entries().is_none());
}

#[test]
fn test_result_round_trip() {
    let result = TodoListResult {
        todos: vec![],
        old_todos: vec![TodoEntry {
            id: "1".into(),
            content: "old".into(),
            status: TodoStatus::Pending,
            active_form: None,
        }],
        checklist: vec![TodoEntry {
            id: "1".into(),
            content: "ship".into(),
            status: TodoStatus::Completed,
            active_form: Some("shipping".into()),
        }],
        total: 0,
        pending: 0,
        in_progress: 0,
        completed: 0,
        cleared: true,
        changes: TodoChanges {
            added: 0,
            removed: 0,
            updated: 1,
        },
        warnings: vec!["none".into()],
    };
    let value = serde_json::to_value(&result).expect("serialize");
    assert_eq!(value["checklist"][0]["activeForm"], "shipping");
    let parsed: TodoListResult = serde_json::from_value(value).expect("deserialize");
    assert_eq!(parsed, result);
    assert_eq!(
        parsed.committed_entries().map(|entries| entries.len()),
        Some(1)
    );
}

#[test]
fn test_status_unknown_pending() {
    let status: TodoStatus = serde_json::from_value(json!("bogus")).expect("status parses");
    assert_eq!(status, TodoStatus::Pending);
    assert_eq!(
        serde_json::to_value(TodoStatus::InProgress).unwrap(),
        json!("in_progress")
    );
}

#[test]
fn test_active_form_alias() {
    let entry: TodoEntry = serde_json::from_value(
        json!({"content": "x", "status": "pending", "active_form": "doing x"}),
    )
    .expect("alias parses");
    assert_eq!(entry.active_form.as_deref(), Some("doing x"));
}

#[test]
fn test_is_todo_result() {
    assert!(is_todo_result(&json!({"todos": []})));
    assert!(is_todo_result(&json!({"checklist": []})));
    assert!(!is_todo_result(&json!({"stdout": "x"})));
    assert!(!is_todo_result(&json!({"todos": [], "error": "failed"})));
    assert!(!is_todo_result(&json!("todos")));
}
