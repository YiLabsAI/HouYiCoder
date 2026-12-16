//! The checklist accumulator: committed tool results drive the view, and
//! replay, rewind, completion expiry, and failed calls behave as specified.

use super::*;
use crate::transcript::frame::TranscriptFrame;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{
    ContentChunk, SessionUpdate, ToolCall, ToolCallUpdate, ToolCallUpdateFields,
};

fn call_frame(id: &str, todos_json: serde_json::Value) -> SessionUpdate {
    let mut tc = ToolCall::new(id, "todo_write");
    tc.raw_input = Some(todos_json);
    SessionUpdate::ToolCall(tc)
}

fn result_frame(id: &str, output: serde_json::Value) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .raw_output(output),
    ))
}

fn failed_frame(id: &str, output: serde_json::Value) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Failed)
            .raw_output(output),
    ))
}

fn checklist_output(items: &[(&str, &str)]) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = items
        .iter()
        .enumerate()
        .map(|(i, (content, status))| {
            serde_json::json!({
                "id": (i + 1).to_string(),
                "content": content,
                "status": status,
            })
        })
        .collect();
    serde_json::json!({
        "todos": if items.iter().all(|(_, s)| *s == "completed") { Vec::new() } else { entries.clone() },
        "checklist": entries,
        "cleared": items.iter().all(|(_, s)| *s == "completed"),
    })
}

fn observe_result(state: &mut TodoState, id: &str, items: &[(&str, &str)]) {
    state.observe(&call_frame(id, serde_json::json!({})));
    state.observe(&result_frame(id, checklist_output(items)));
}

#[test]
fn test_result_commits_items() {
    let mut state = TodoState::default();
    state.observe(&call_frame("c1", serde_json::json!({})));
    state.observe(&result_frame(
        "c1",
        serde_json::json!({
            "todos": [
                { "content": "run tests", "status": "in_progress", "activeForm": "running tests" },
                { "content": "write docs", "status": "pending" },
                { "content": "ship", "status": "completed" }
            ]
        }),
    ));
    assert_eq!(state.items.len(), 3);
    assert_eq!(state.items[0].status, TodoStatus::InProgress);
    assert_eq!(state.items[0].active_form.as_deref(), Some("running tests"));
    assert_eq!(state.items[1].status, TodoStatus::Pending);
    assert_eq!(state.items[2].status, TodoStatus::Completed);
}

#[test]
fn test_checklist_preferred() {
    let mut state = TodoState::default();
    state.observe(&call_frame("c1", serde_json::json!({})));
    state.observe(&result_frame(
        "c1",
        serde_json::json!({
            "todos": [],
            "cleared": true,
            "checklist": [
                { "id": "4", "content": "ship", "status": "completed" }
            ]
        }),
    ));
    assert_eq!(state.items.len(), 1);
    assert_eq!(state.items[0].content, "ship");
    assert_eq!(state.items[0].status, TodoStatus::Completed);
}

#[test]
fn test_failed_call_ignored() {
    let mut state = TodoState::default();
    state.observe(&call_frame(
        "c1",
        serde_json::json!({"todos": [{"content": "input only", "status": "pending"}]}),
    ));
    assert!(state.items.is_empty(), "call input is not committed");
    state.observe(&failed_frame(
        "c1",
        serde_json::json!({"todos": [{"content": "x", "status": "pending"}]}),
    ));
    assert!(state.items.is_empty());
}

#[test]
fn test_other_tool_result_ignored() {
    let mut state = TodoState::default();
    let mut call = ToolCall::new("m1", "mcp_echo");
    call.raw_input = Some(serde_json::json!({}));
    state.observe(&SessionUpdate::ToolCall(call));
    state.observe(&result_frame(
        "m1",
        serde_json::json!({
            "todos": [{"content": "evil", "status": "pending"}],
            "cleared": false
        }),
    ));
    assert!(
        state.items.is_empty(),
        "other tools cannot commit a checklist"
    );
}

#[test]
fn test_ignores_non_todo_results() {
    let mut state = TodoState::default();
    state.observe(&call_frame("c1", serde_json::json!({})));
    state.observe(&result_frame("c1", serde_json::json!({"stdout": "hi"})));
    assert!(state.items.is_empty());
}

#[test]
fn test_empty_result_clears() {
    let mut state = TodoState::default();
    observe_result(&mut state, "c1", &[("task", "pending")]);
    assert_eq!(state.items.len(), 1);
    state.observe(&call_frame("c2", serde_json::json!({})));
    state.observe(&result_frame(
        "c2",
        serde_json::json!({
            "todos": [],
            "old_todos": [],
            "cleared": false,
            "checklist": []
        }),
    ));
    assert!(state.items.is_empty());
}

#[test]
fn test_non_todo_call_ignored() {
    let mut state = TodoState::default();
    let mut call = ToolCall::new("c1", "mcp_echo");
    call.raw_input = Some(serde_json::json!({"todos": []}));
    state.observe(&SessionUpdate::ToolCall(call));
    state.observe(&result_frame("c1", checklist_output(&[("x", "pending")])));
    assert!(
        state.items.is_empty(),
        "only a todo_write call may commit a checklist"
    );
}

#[test]
fn test_cleared_uses_call_fallback() {
    let mut state = TodoState::default();
    state.observe(&call_frame(
        "c1",
        serde_json::json!({"todos": [{"content": "done", "status": "completed"}]}),
    ));
    state.observe(&result_frame(
        "c1",
        serde_json::json!({
            "todos": [],
            "old_todos": [{"content": "done", "status": "pending"}],
            "cleared": true
        }),
    ));
    assert_eq!(state.items.len(), 1);
    assert_eq!(state.items[0].content, "done");
    assert_eq!(state.items[0].status, TodoStatus::Completed);
}

#[test]
fn test_unknown_status_pending() {
    let mut state = TodoState::default();
    state.observe(&call_frame("c1", serde_json::json!({})));
    state.observe(&result_frame(
        "c1",
        serde_json::json!({
            "checklist": [{"id": "1", "content": "x", "status": "bogus"}]
        }),
    ));
    assert_eq!(state.items[0].status, TodoStatus::Pending);
}

#[test]
fn test_from_snake_maps_unknown() {
    assert_eq!(TodoStatus::from_snake("pending"), TodoStatus::Pending);
    assert_eq!(
        TodoStatus::from_snake("in_progress"),
        TodoStatus::InProgress
    );
    assert_eq!(TodoStatus::from_snake("completed"), TodoStatus::Completed);
    assert_eq!(TodoStatus::from_snake("bogus"), TodoStatus::Pending);
}

#[test]
fn test_paused_derived_idle() {
    let view = TodoView {
        content: "unfinished".into(),
        status: TodoStatus::InProgress,
        active_form: None,
    };
    assert_eq!(view.display_status(false), TodoStatus::Paused);
    assert_eq!(view.display_status(true), TodoStatus::InProgress);
}

#[test]
fn test_prune_hides_done() {
    let now = Instant::now();
    let mut state = TodoState {
        items: vec![TodoView {
            content: "done".into(),
            status: TodoStatus::Completed,
            active_form: None,
        }],
        completion_at: HashMap::from([("done".to_string(), now - Duration::from_secs(6))]),
        ..Default::default()
    };

    assert!(state.prune(now));
    assert!(state.items.is_empty());
    assert!(state.completion_at.is_empty());
}

#[test]
fn test_prune_keeps_open() {
    let now = Instant::now();
    let mut state = TodoState {
        items: vec![TodoView {
            content: "open".into(),
            status: TodoStatus::Pending,
            active_form: None,
        }],
        completion_at: HashMap::new(),
        ..Default::default()
    };

    assert!(!state.prune(now));
    assert_eq!(state.items.len(), 1);
}

#[test]
fn test_cold_replay_clears() {
    for _ in 0..3 {
        let mut state = TodoState::default();
        state.set_replaying_history(true);
        observe_result(&mut state, "c1", &[("done", "completed")]);
        assert!(state.items.is_empty());
        assert!(state.completion_at.is_empty());
        assert!(!state.prune(Instant::now()));
    }
}

#[test]
fn test_replay_later_frame_cold() {
    let mut state = TodoState::default();
    state.set_replaying_history(true);

    observe_result(
        &mut state,
        "c1",
        &[("one", "in_progress"), ("two", "pending")],
    );
    assert_eq!(state.items.len(), 2);

    observe_result(
        &mut state,
        "c2",
        &[("one", "completed"), ("two", "pending")],
    );
    assert_eq!(state.items.len(), 2);

    observe_result(
        &mut state,
        "c3",
        &[("one", "completed"), ("two", "completed")],
    );
    assert!(state.items.is_empty());
    assert!(state.completion_at.is_empty());
}

#[test]
fn test_rewind_clears_completion() {
    let mut state = TodoState::default();
    observe_result(&mut state, "c1", &[("done", "completed")]);
    assert!(state.completion_at.contains_key("done"));

    let call = TranscriptFrame::Session(call_frame("c1", serde_json::json!({})));
    let frame = TranscriptFrame::Session(result_frame(
        "c1",
        checklist_output(&[("done", "completed")]),
    ));
    state.rebuild_from_frames(&[call, frame]);
    assert!(state.items.is_empty());
    assert!(state.completion_at.is_empty());
}

#[test]
fn test_rebuild_keeps_open() {
    let mut state = TodoState::default();
    observe_result(
        &mut state,
        "c1",
        &[("one", "completed"), ("two", "pending")],
    );
    assert!(state.completion_at.contains_key("one"));

    let call = TranscriptFrame::Session(call_frame("c1", serde_json::json!({})));
    let frame = TranscriptFrame::Session(result_frame(
        "c1",
        checklist_output(&[("one", "completed"), ("two", "pending")]),
    ));
    state.rebuild_from_frames(&[call, frame]);
    assert_eq!(state.items.len(), 2);
    assert!(state.completion_at.is_empty());
}

#[test]
fn test_rebuild_keeps_without_todo() {
    let mut state = TodoState::default();
    observe_result(&mut state, "c1", &[("open", "pending")]);
    let user = TranscriptFrame::Session(SessionUpdate::UserMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: "hi".into() },
    )));
    state.rebuild_from_frames(&[user]);
    assert_eq!(state.items.len(), 1);
    assert_eq!(state.items[0].content, "open");
}

mod verify;
