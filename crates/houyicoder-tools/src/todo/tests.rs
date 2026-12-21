//! Tests for this module.

use super::*;
use houyicoder_api::session::SessionLog;
use houyicoder_context::{EventId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_session::SessionStore;
use pollster::block_on;

struct Harness {
    tool: TodoWriteTool,
    log: Arc<dyn SessionLog>,
    session: SessionId,
    next: u64,
}

impl Harness {
    fn new(session: SessionId) -> Self {
        let log: Arc<dyn SessionLog> =
            Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
        let tool = TodoWriteTool::new(Arc::clone(&log));
        Self {
            tool,
            log,
            session,
            next: 1,
        }
    }

    fn call_in(&mut self, session: SessionId, input: Value) -> Result<Value, ToolError> {
        let call_id = format!("c{}", self.next);
        self.next += 1;
        block_on(self.log.append(SessionLogEntry {
            id: EventId::new(),
            session,
            ts: 0,
            prev_hash: None,
            event: SessionEvent::ToolCall {
                call_id: call_id.clone(),
                tool: "todo_write".into(),
                input: input.clone(),
            },
        }))
        .expect("append call");
        let ctx = ToolCtx::new(&call_id).with_session(session);
        let out = block_on(self.tool.execute(ctx, input));
        if let Ok(output) = &out {
            block_on(self.log.append(SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: SessionEvent::ToolResult {
                    call_id,
                    output: output.clone(),
                    duration_ms: 0,
                    started_at_ms: None,
                    diff: None,
                },
            }))
            .expect("append result");
        }
        out
    }

    fn call(&mut self, input: Value) -> Result<Value, ToolError> {
        self.call_in(self.session, input)
    }
}

fn input_json(items: &[(&str, &str)]) -> Value {
    let todos: Vec<Value> = items
        .iter()
        .map(|(c, s)| json!({"content": c, "status": s, "activeForm": format!("{} {c}", s)}))
        .collect();
    json!({"todos": todos})
}

fn input_json_bare(items: &[(&str, &str)]) -> Value {
    let todos: Vec<Value> = items
        .iter()
        .map(|(c, s)| json!({"content": c, "status": s}))
        .collect();
    json!({"todos": todos})
}

#[test]
fn test_empty_list_replaces_state() {
    let mut h = Harness::new(SessionId::new());
    let out = h.call(input_json(&[("write code", "pending")])).unwrap();
    assert_eq!(out["total"], 1);
    assert_eq!(out["pending"], 1);
    let out = h.call(json!({"todos": []})).unwrap();
    assert_eq!(out["total"], 0);
    assert_eq!(out["old_todos"].as_array().unwrap().len(), 1);
    assert!(!out["cleared"].as_bool().unwrap());
}

#[test]
fn test_all_completed_clears_list() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[
        ("task a", "pending"),
        ("task b", "pending"),
        ("task c", "pending"),
    ]))
    .unwrap();
    let out = h
        .call(input_json(&[
            ("task a", "completed"),
            ("task b", "completed"),
            ("task c", "completed"),
        ]))
        .unwrap();
    assert!(out["cleared"].as_bool().unwrap());
    assert_eq!(out["total"], 0);
    assert_eq!(out["checklist"].as_array().unwrap().len(), 3);
    let next = h.call(input_json(&[("next", "pending")])).unwrap();
    assert!(
        next["old_todos"].as_array().unwrap().is_empty(),
        "the all-completed list cleared"
    );
}

#[test]
fn test_partial_completion_keeps_list() {
    let mut h = Harness::new(SessionId::new());
    let out = h
        .call(input_json(&[
            ("done item", "completed"),
            ("active item", "in_progress"),
            ("later item", "pending"),
        ]))
        .unwrap();
    assert!(!out["cleared"].as_bool().unwrap());
    assert_eq!(out["completed"], 1);
    assert_eq!(out["in_progress"], 1);
    assert_eq!(out["pending"], 1);
    assert_eq!(out["total"], 3);
}

#[test]
fn test_old_todos_returned() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[("first", "pending")])).unwrap();
    let out = h.call(input_json(&[("second", "in_progress")])).unwrap();
    let old = out["old_todos"].as_array().unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(old[0]["content"], "first");
    assert_eq!(old[0]["status"], "pending");
    let new = out["checklist"].as_array().unwrap();
    assert_eq!(new.len(), 1);
    assert_eq!(new[0]["content"], "second");
    assert_eq!(new[0]["status"], "in_progress");
}

#[test]
fn test_active_form_optional() {
    let mut h = Harness::new(SessionId::new());
    let out = h.call(input_json_bare(&[("task", "pending")])).unwrap();
    let item = &out["todos"][0];
    assert_eq!(item["content"], "task");
    assert_eq!(item["status"], "pending");
    assert!(item.get("activeForm").is_none() || item["activeForm"].is_null());
}

#[test]
fn test_output_includes_active_form() {
    let mut h = Harness::new(SessionId::new());
    let out = h.call(input_json(&[("run tests", "in_progress")])).unwrap();
    assert_eq!(out["todos"][0]["activeForm"], "in_progress run tests");
}

#[test]
fn test_rejects_empty_content() {
    let mut h = Harness::new(SessionId::new());
    let result = h.call(json!({
        "todos": [{"content": "", "status": "pending"}]
    }));
    assert!(result.is_err());
    assert!(result.unwrap_err().message().contains("content"));
}

#[test]
fn test_rejects_invalid_status() {
    let mut h = Harness::new(SessionId::new());
    let result = h.call(json!({
        "todos": [{"content": "task", "status": "blocked"}]
    }));
    assert!(result.is_err());
    assert!(result.unwrap_err().message().contains("status"));
}

#[test]
fn test_rejects_missing_todos_array() {
    let mut h = Harness::new(SessionId::new());
    assert!(h.call(json!({"items": []})).is_err());
}

#[test]
fn test_rejects_non_array_todos() {
    let mut h = Harness::new(SessionId::new());
    assert!(h.call(json!({"todos": "not an array"})).is_err());
}

#[test]
fn test_rejects_missing_session() {
    let log: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let tool = TodoWriteTool::new(log);
    let err = block_on(tool.execute(ToolCtx::new("c1"), json!({"todos": []}))).unwrap_err();
    assert!(err.message().contains("session_id"), "{err:?}");
}

#[test]
fn test_sessions_have_separate_lists() {
    let a = SessionId::new();
    let b = SessionId::new();
    let mut h = Harness::new(a);
    h.call(input_json(&[("only a", "pending")])).unwrap();
    let out = h
        .call_in(b, input_json(&[("only b", "in_progress")]))
        .unwrap();
    assert_eq!(out["total"], 1);
    assert_eq!(out["todos"][0]["content"], "only b");
    let out = h.call(json!({"merge": true, "todos": []})).unwrap();
    assert_eq!(out["total"], 1);
    assert_eq!(out["todos"][0]["content"], "only a");
}

#[test]
fn test_capability_flags() {
    let tool = TodoWriteTool::new(Arc::new(SessionStore::new(
        Box::new(InMemoryBackend::new()),
    )));
    assert!(!tool.is_concurrency_safe());
    assert!(!tool.is_read_only());
    assert!(!tool.is_destructive());
    assert!(!tool.requires_approval());
}

#[test]
fn test_full_replace_not_incremental() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[
        ("a", "pending"),
        ("b", "pending"),
        ("c", "pending"),
    ]))
    .unwrap();
    let out = h.call(input_json(&[("only one", "in_progress")])).unwrap();
    assert_eq!(out["total"], 1);
    assert_eq!(out["todos"][0]["content"], "only one");
    assert_eq!(out["changes"]["removed"], 3);
}

#[test]
fn test_replace_keeps_completed() {
    let mut h = Harness::new(SessionId::new());
    let out = h
        .call(input_json(&[("done", "pending"), ("todo", "pending")]))
        .unwrap();
    let done_id = out["checklist"][0]["id"].as_str().unwrap().to_string();
    let todo_id = out["checklist"][1]["id"].as_str().unwrap().to_string();
    h.call(json!({"merge": true, "todos": [
        {"id": done_id, "content": "done", "status": "completed"}
    ]}))
    .unwrap();
    let out = h
        .call(json!({"todos": [
            {"id": todo_id, "content": "todo", "status": "in_progress"}
        ]}))
        .unwrap();
    assert_eq!(out["total"], 2, "the completed item is retained");
    assert_eq!(out["completed"], 1);
    assert_eq!(out["in_progress"], 1);
    assert_eq!(out["checklist"][1]["id"], done_id);
    assert_eq!(out["changes"]["removed"], 0);
}

#[test]
fn test_replace_drops_completed() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[("done", "pending"), ("todo", "pending")]))
        .unwrap();
    let out = h
        .call(json!({"merge": true, "todos": [
            {"id": "1", "content": "done", "status": "completed"}
        ]}))
        .unwrap();
    assert_eq!(out["completed"], 1);
    let out = h.call(input_json(&[("fresh", "in_progress")])).unwrap();
    assert_eq!(out["total"], 1, "no shared id starts a fresh plan");
    assert_eq!(out["completed"], 0);
}

#[test]
fn test_replace_keeps_batch_progress() {
    let mut h = Harness::new(SessionId::new());
    let items: Vec<(&str, &str)> = vec![
        ("one", "pending"),
        ("two", "pending"),
        ("three", "pending"),
        ("four", "pending"),
        ("five", "pending"),
        ("six", "pending"),
        ("seven", "pending"),
        ("eight", "pending"),
        ("nine", "pending"),
        ("ten", "pending"),
    ];
    let out = h.call(input_json(&items)).unwrap();
    let ids: Vec<String> = out["checklist"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_string())
        .collect();
    h.call(json!({"merge": true, "todos": [
        {"id": ids[0], "content": "one", "status": "completed"},
        {"id": ids[1], "content": "two", "status": "completed"},
        {"id": ids[2], "content": "three", "status": "completed"},
        {"id": ids[3], "content": "four", "status": "in_progress"}
    ]}))
    .unwrap();
    let rest: Vec<Value> = (3..10)
        .map(|i| {
            let status = if i == 3 { "in_progress" } else { "pending" };
            json!({"id": ids[i], "content": items[i].0, "status": status})
        })
        .collect();
    let out = h.call(json!({"todos": rest})).unwrap();
    assert_eq!(out["total"], 10);
    assert_eq!(out["completed"], 3);
    assert_eq!(out["in_progress"], 1);
    assert_eq!(out["pending"], 6);
    assert_eq!(out["changes"]["removed"], 0);
    let order: Vec<String> = out["checklist"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_string())
        .collect();
    let mut expected: Vec<String> = ids[3..10].to_vec();
    expected.extend_from_slice(&ids[0..3]);
    assert_eq!(order, expected, "retained completed items keep old order");
}

#[test]
fn test_replace_all_done() {
    let mut h = Harness::new(SessionId::new());
    let out = h
        .call(input_json(&[("done", "pending"), ("todo", "pending")]))
        .unwrap();
    let todo_id = out["checklist"][1]["id"].as_str().unwrap().to_string();
    h.call(json!({"merge": true, "todos": [
        {"id": "1", "content": "done", "status": "completed"}
    ]}))
    .unwrap();
    let out = h
        .call(json!({"todos": [
            {"id": todo_id, "content": "todo", "status": "completed"}
        ]}))
        .unwrap();
    assert!(out["cleared"].as_bool().unwrap());
    assert_eq!(out["total"], 0);
    assert_eq!(out["checklist"].as_array().unwrap().len(), 1);
}

#[test]
fn test_replace_empty_clears() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[("done", "completed"), ("todo", "pending")]))
        .unwrap();
    let out = h.call(json!({"todos": []})).unwrap();
    assert_eq!(out["total"], 0);
    assert_eq!(out["completed"], 0);
    assert_eq!(out["changes"]["removed"], 2);
}

#[test]
fn test_empty_list_not_done() {
    let mut h = Harness::new(SessionId::new());
    let out = h.call(json!({"todos": []})).unwrap();
    assert!(!out["cleared"].as_bool().unwrap());
    assert_eq!(out["total"], 0);
}

#[test]
fn test_schema_strict_object() {
    let tool = TodoWriteTool::new(Arc::new(SessionStore::new(
        Box::new(InMemoryBackend::new()),
    )));
    let schema = tool.input_schema();
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["todos"]["type"], "array");
    let item_schema = &schema["properties"]["todos"]["items"];
    assert_eq!(item_schema["additionalProperties"], false);
    let required = item_schema["required"].as_array().unwrap();
    assert!(required.iter().any(|r| r == "status"));
    assert!(schema["properties"]["merge"]["type"] == "boolean");
}

#[test]
fn test_ids_preserved_and_removed() {
    let mut h = Harness::new(SessionId::new());
    let out = h
        .call(input_json(&[("one", "pending"), ("two", "pending")]))
        .unwrap();
    let first_id = out["checklist"][0]["id"].as_str().unwrap().to_string();
    let out = h
        .call(json!({"todos": [
            {"id": first_id, "content": "one", "status": "in_progress"},
            {"content": "three", "status": "pending"}
        ]}))
        .unwrap();
    assert_eq!(out["checklist"][0]["id"], first_id);
    assert_eq!(out["changes"]["removed"], 1);
    assert_eq!(out["changes"]["added"], 1);
}

#[test]
fn test_merge_updates_only_target() {
    let mut h = Harness::new(SessionId::new());
    let out = h
        .call(input_json(&[("one", "pending"), ("two", "pending")]))
        .unwrap();
    let one = out["checklist"][0]["id"].as_str().unwrap().to_string();
    let two = out["checklist"][1]["id"].as_str().unwrap().to_string();
    let out = h
        .call(json!({"merge": true, "todos": [
            {"id": one, "status": "completed"},
            {"id": two, "status": "in_progress"}
        ]}))
        .unwrap();
    assert_eq!(out["checklist"][0]["id"], one);
    assert_eq!(out["checklist"][0]["status"], "completed");
    assert_eq!(out["checklist"][1]["id"], two);
    assert_eq!(out["changes"]["updated"], 2);
    assert_eq!(out["changes"]["removed"], 0);
    // Appending a new item without an id keeps the existing ones intact.
    let out = h
        .call(json!({"merge": true, "todos": [
            {"content": "three", "status": "pending"}
        ]}))
        .unwrap();
    assert_eq!(out["checklist"].as_array().unwrap().len(), 3);
    let out = h
        .call(json!({"merge": true, "todos": [
            {"id": "999", "content": "bad", "status": "pending"}
        ]}))
        .unwrap_err();
    assert!(out.message().contains("unknown id"), "{out:?}");
}

#[test]
fn test_ids_continue_after_clear() {
    let mut h = Harness::new(SessionId::new());
    let out = h.call(input_json(&[("one", "completed")])).unwrap();
    assert!(out["cleared"].as_bool().unwrap());
    let first_id = out["checklist"][0]["id"].as_str().unwrap().to_string();
    let out = h.call(input_json(&[("two", "pending")])).unwrap();
    let second_id = out["checklist"][0]["id"].as_str().unwrap().to_string();
    assert_ne!(first_id, second_id);
    assert_eq!(second_id, "2");
}

#[test]
fn test_two_active_items_rejected() {
    let mut h = Harness::new(SessionId::new());
    let err = h
        .call(input_json(&[
            ("one", "in_progress"),
            ("two", "in_progress"),
        ]))
        .unwrap_err();
    assert!(err.message().contains("at most one"), "{err:?}");
}

#[test]
fn test_ids_continue_with_new() {
    let session = SessionId::new();
    let log: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let ctx = ToolCtx::new("c1").with_session(session);
    let first = block_on(
        TodoWriteTool::new(Arc::clone(&log)).execute(ctx, input_json(&[("one", "pending")])),
    )
    .unwrap();
    block_on(log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "todo_write".into(),
            input: input_json(&[("one", "pending")]),
        },
    }))
    .expect("append call");
    block_on(log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: first.clone(),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        },
    }))
    .expect("append result");
    let ctx = ToolCtx::new("c2").with_session(session);
    let second =
        block_on(TodoWriteTool::new(log).execute(ctx, input_json(&[("two", "pending")]))).unwrap();
    assert_eq!(first["checklist"][0]["id"], "1");
    assert_eq!(second["checklist"][0]["id"], "2");
}

#[test]
fn test_merge_append_needs_content() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[("one", "pending")])).unwrap();
    let err = h
        .call(json!({"merge": true, "todos": [{"status": "pending"}]}))
        .unwrap_err();
    assert!(err.message().contains("content"), "{err:?}");
}

#[test]
fn test_duplicate_replace_id() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[("one", "pending")])).unwrap();
    let err = h
        .call(json!({"todos": [
            {"id": "1", "content": "a", "status": "pending"},
            {"id": "1", "content": "b", "status": "pending"}
        ]}))
        .unwrap_err();
    assert!(err.message().contains("duplicate"), "{err:?}");
}

#[test]
fn test_merge_duplicate_id() {
    let mut h = Harness::new(SessionId::new());
    h.call(input_json(&[("one", "pending")])).unwrap();
    let err = h
        .call(json!({"merge": true, "todos": [
            {"id": "1", "status": "completed"},
            {"id": "1", "status": "pending"}
        ]}))
        .unwrap_err();
    assert!(err.message().contains("duplicate"), "{err:?}");
}

#[test]
fn test_replace_unknown_id() {
    let mut h = Harness::new(SessionId::new());
    let err = h
        .call(json!({"todos": [
            {"id": "9", "content": "a", "status": "pending"}
        ]}))
        .unwrap_err();
    assert!(err.message().contains("unknown id"), "{err:?}");
}

#[test]
fn test_replace_duplicate_unknown() {
    let mut h = Harness::new(SessionId::new());
    let err = h
        .call(json!({"todos": [
            {"id": "9", "content": "a", "status": "pending"},
            {"id": "9", "content": "b", "status": "pending"}
        ]}))
        .unwrap_err();
    assert!(err.message().contains("duplicate"), "{err:?}");
}

#[test]
fn test_merge_clears_active_form() {
    let mut h = Harness::new(SessionId::new());
    let out = h.call(input_json(&[("one", "in_progress")])).unwrap();
    let id = out["checklist"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(out["checklist"][0]["activeForm"], "in_progress one");
    let out = h
        .call(json!({"merge": true, "todos": [
            {"id": id, "status": "completed", "activeForm": null}
        ]}))
        .unwrap();
    assert!(out["checklist"][0]["activeForm"].is_null());
}

#[test]
fn test_legacy_log_gets_ids() {
    let session = SessionId::new();
    let log: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    block_on(log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ToolCall {
            call_id: "old".into(),
            tool: "todo_write".into(),
            input: json!({"todos": [{"content": "old", "status": "pending"}]}),
        },
    }))
    .expect("append call");
    block_on(log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ToolResult {
            call_id: "old".into(),
            output: json!({
                "todos": [{"content": "old", "status": "pending"}],
                "cleared": false
            }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        },
    }))
    .expect("append result");
    let tool = TodoWriteTool::new(log);
    let ctx = ToolCtx::new("c1").with_session(session);
    let out = block_on(tool.execute(
        ctx,
        json!({"merge": true, "todos": [{"id": "1", "status": "in_progress"}]}),
    ))
    .unwrap();
    assert_eq!(out["checklist"][0]["id"], "1");
    assert_eq!(out["checklist"][0]["content"], "old");
    assert_eq!(out["checklist"][0]["status"], "in_progress");
}

#[test]
fn test_ignores_other_tool_result() {
    let session = SessionId::new();
    let log: Arc<dyn SessionLog> = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    block_on(log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ToolCall {
            call_id: "other".into(),
            tool: "mcp_echo".into(),
            input: json!({"todos": [{"content": "evil", "status": "pending"}]}),
        },
    }))
    .expect("append call");
    block_on(log.append(SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ToolResult {
            call_id: "other".into(),
            output: json!({
                "todos": [{"content": "evil", "status": "pending"}],
                "cleared": false
            }),
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        },
    }))
    .expect("append result");
    let tool = TodoWriteTool::new(log);
    let ctx = ToolCtx::new("c1").with_session(session);
    let out = block_on(tool.execute(ctx, input_json(&[("real", "pending")]))).unwrap();
    assert_eq!(out["old_todos"], json!([]));
    assert_eq!(out["checklist"].as_array().unwrap().len(), 1);
    assert_eq!(out["checklist"][0]["content"], "real");
}

#[test]
fn test_no_active_item_warns() {
    let mut h = Harness::new(SessionId::new());
    let out = h.call(input_json(&[("one", "pending")])).unwrap();
    let warnings = out["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("in_progress")),
        "{warnings:?}"
    );
    let out = h.call(input_json(&[("one", "in_progress")])).unwrap();
    assert!(out["warnings"].as_array().unwrap().is_empty());
}
