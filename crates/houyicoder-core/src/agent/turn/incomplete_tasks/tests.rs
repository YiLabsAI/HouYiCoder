//! Unit tests for incomplete task detection and continuation hints.

use super::*;
use houyicoder_context::{EventId, SessionId};
use serde_json::json;

fn make_entry(event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 1000,
        prev_hash: None,
        event,
    }
}

fn todo_call(call_id: &str, input: Value) -> SessionLogEntry {
    make_entry(SessionEvent::ToolCall {
        call_id: call_id.into(),
        tool: "todo_write".into(),
        input,
    })
}

#[test]
fn test_incomplete_todos_detected() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "Fix the bugs".into(),
        }),
        make_entry(SessionEvent::ToolCall {
            call_id: "c1".into(),
            tool: "todo_write".into(),
            input: json!({
                "todos": [
                    { "content": "task 1", "status": "completed" },
                    { "content": "task 2", "status": "pending" },
                ]
            }),
        }),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [
                    { "content": "task 1", "status": "completed" },
                    { "content": "task 2", "status": "pending" },
                ],
                "pending": 1,
                "in_progress": 0,
                "completed": 1,
                "cleared": false,
            }),
            duration_ms: 5,
            started_at_ms: None,
            diff: None,
        }),
    ];

    let hint = check_incomplete_tasks(&events);
    assert!(hint.is_some());
    let msg = hint.unwrap();
    assert!(msg.contains("incomplete item(s)"));
    assert!(msg.contains("task 2"));
}

#[test]
fn test_completed_todos_pass() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "Fix the bugs".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [
                    { "content": "task 1", "status": "completed" },
                    { "content": "task 2", "status": "completed" },
                ],
                "pending": 0,
                "in_progress": 0,
                "completed": 2,
                "cleared": true,
            }),
            duration_ms: 5,
            started_at_ms: None,
            diff: None,
        }),
    ];

    assert!(check_incomplete_tasks(&events).is_none());
}

#[test]
fn test_empty_todos_pass() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "Fix the bugs".into(),
        }),
        todo_call("c1", json!({"todos": []})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [],
                "pending": 0,
                "in_progress": 0,
                "completed": 0,
                "cleared": true,
            }),
            duration_ms: 5,
            started_at_ms: None,
            diff: None,
        }),
    ];

    assert!(check_incomplete_tasks(&events).is_none());
}

#[test]
fn test_stale_prior_turn_ignored() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "Old multi-step task".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [
                    { "content": "old pending task", "status": "pending" },
                ],
                "pending": 1,
                "in_progress": 0,
                "completed": 0,
                "cleared": false,
            }),
            duration_ms: 5,
            started_at_ms: None,
            diff: None,
        }),
        make_entry(SessionEvent::UserInput {
            text: "What branch am I on?".into(),
        }),
    ];

    assert!(check_incomplete_tasks(&events).is_none());
}

#[test]
fn test_background_task_waits() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "Run suite and fix".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [
                    { "content": "run suite", "status": "in_progress" },
                ],
                "pending": 0,
                "in_progress": 1,
                "completed": 0,
                "cleared": false,
            }),
            duration_ms: 5,
            started_at_ms: None,
            diff: None,
        }),
        make_entry(SessionEvent::ToolResult {
            call_id: "c2".into(),
            output: json!({
                "stdout": "",
                "stderr": "moved to the background as task #1",
                "background_task": 1,
            }),
            duration_ms: 15_000,
            started_at_ms: None,
            diff: None,
        }),
    ];

    assert!(check_incomplete_tasks(&events).is_none());

    events.push(make_entry(SessionEvent::NotificationInjected {
        child_session_id: "task-1".into(),
        turn: 1,
        order: 0,
        topic: "task".into(),
        summary: "task #1 finished".into(),
        capture: None,
    }));

    assert!(check_incomplete_tasks(&events).is_some());
}

#[test]
fn test_mid_turn_resets_cap() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "Do work".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [
                    { "content": "task 1", "status": "pending" },
                ],
                "pending": 1,
                "in_progress": 0,
                "completed": 0,
                "cleared": false,
            }),
            duration_ms: 5,
            started_at_ms: None,
            diff: None,
        }),
    ];

    for _ in 0..MAX_TODO_CONTINUATIONS {
        let hint = check_incomplete_tasks(&events).expect("hint before cap");
        events.push(make_entry(SessionEvent::MetaUser { text: hint }));
    }
    assert!(check_incomplete_tasks(&events).is_none());

    events.push(make_entry(SessionEvent::MidTurnInput {
        text: "keep going with the new parameters".into(),
        pending_input_id: None,
    }));
    assert!(check_incomplete_tasks(&events).is_some());
}

/// A checklist with pending work and no active item reminds the model after
/// N tool steps, repeats every N steps, and stops once an item is active.
#[test]
fn test_step_reminder_fires() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship it".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [{"id": "1", "content": "build", "status": "pending"}],
                "cleared": false
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    let mut events = events;
    let mut fired = Vec::new();
    for step in 1..=104usize {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("step-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
        if let Some(reminder) = check_step_reminder(&events) {
            assert_eq!(reminder.reason, "no_active_item");
            assert!(reminder.message.contains("(id 1)"), "{}", reminder.message);
            fired.push(step);
            events.push(make_entry(SessionEvent::MetaUser {
                text: reminder.message,
            }));
        }
    }
    let expected: Vec<usize> = (1..=13).map(|n| n * TODO_REMINDER_STEPS).collect();
    assert_eq!(
        fired, expected,
        "one reminder each interval through step 104"
    );
    events.push(todo_call("c2", json!({})));
    events.push(make_entry(SessionEvent::ToolResult {
        call_id: "c2".into(),
        output: json!({
            "todos": [{"id": "1", "content": "build", "status": "in_progress"}],
            "cleared": false
        }),
        duration_ms: 1,
        started_at_ms: None,
        diff: None,
    }));
    assert!(
        check_step_reminder(&events).is_none(),
        "an active item stops the reminder"
    );
}

#[test]
fn test_step_reminder_stale() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship it".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [{"id": "1", "content": "build", "status": "in_progress"}],
                "cleared": false
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    for step in 1..=TODO_REMINDER_STEPS {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("step-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    let reminder = check_step_reminder(&events).expect("stale checklist reminder");
    assert_eq!(reminder.reason, "stale_checklist");
    assert_eq!(reminder.steps, TODO_REMINDER_STEPS);
}

#[test]
fn test_non_todo_result_ignored() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "do work".into(),
        }),
        make_entry(SessionEvent::ToolCall {
            call_id: "m1".into(),
            tool: "mcp_echo".into(),
            input: json!({}),
        }),
        make_entry(SessionEvent::ToolResult {
            call_id: "m1".into(),
            output: json!({
                "todos": [{"content": "evil", "status": "pending"}],
                "cleared": false
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    assert!(check_incomplete_tasks(&events).is_none());
}

#[test]
fn test_reminder_omits_blank_id() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship it".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [{"content": "old", "status": "pending"}],
                "cleared": false
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    for step in 1..=TODO_REMINDER_STEPS {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("step-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    let reminder = check_step_reminder(&events).expect("legacy reminder");
    assert!(
        reminder.message.contains("- [pending] old"),
        "{}",
        reminder.message
    );
    assert!(!reminder.message.contains("(id )"), "{}", reminder.message);
}

#[test]
fn test_snapshot_reminder_skips_complete() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [],
                "checklist": [{"id": "1", "content": "build", "status": "completed"}],
                "cleared": true
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    for step in 1..=TODO_REMINDER_STEPS {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("step-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    let mut tracker = ChecklistReminder::new();
    assert!(snapshot_reminder(&events, &mut tracker).is_none());
    assert_eq!(tracker.checklist_present, Some(false));
}

#[test]
fn test_snapshot_reminder_due() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [{"id": "1", "content": "build", "status": "pending"}],
                "cleared": false
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    let mut tracker = ChecklistReminder::new();
    tracker.steps = TODO_REMINDER_STEPS;
    assert!(snapshot_reminder(&events, &mut tracker).is_none());
    assert_eq!(tracker.checklist_present, Some(true));
    for step in 1..=TODO_REMINDER_STEPS {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("step-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    let reminder = snapshot_reminder(&events, &mut tracker).expect("reminder due");
    assert_eq!(reminder.reason, "no_active_item");
    assert_eq!(tracker.steps, 0);
}

#[test]
fn test_step_reminder_complete() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [],
                "checklist": [{"id": "1", "content": "build", "status": "completed"}],
                "cleared": true
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    assert!(check_step_reminder(&events).is_none());
}

#[test]
fn test_step_reminder_active_recent() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship".into(),
        }),
        todo_call("c1", json!({})),
    ];
    for step in 1..=6 {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("before-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    events.push(make_entry(SessionEvent::ToolResult {
        call_id: "c1".into(),
        output: json!({
            "todos": [{"id": "1", "content": "build", "status": "in_progress"}],
            "cleared": false
        }),
        duration_ms: 1,
        started_at_ms: None,
        diff: None,
    }));
    for step in 1..=2 {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("after-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    assert!(check_step_reminder(&events).is_none());
}

#[test]
fn test_step_reminder_new_turn() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [{"id": "1", "content": "build", "status": "in_progress"}],
                "cleared": false
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
        make_entry(SessionEvent::UserInput {
            text: "continue".into(),
        }),
    ];
    for step in 1..=TODO_REMINDER_STEPS {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("step-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    let reminder = check_step_reminder(&events).expect("stale reminder");
    assert_eq!(reminder.reason, "stale_checklist");
}

#[test]
fn test_legacy_cleared_uses_input() {
    let mut events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship".into(),
        }),
        todo_call(
            "c1",
            json!({"todos": [{"content": "old", "status": "pending"}]}),
        ),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({
                "todos": [],
                "old_todos": [{"content": "old", "status": "pending"}],
                "cleared": true
            }),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    for step in 1..=TODO_REMINDER_STEPS {
        events.push(make_entry(SessionEvent::ToolCall {
            call_id: format!("step-{step}"),
            tool: "bash".into(),
            input: json!({"command": "echo x"}),
        }));
    }
    let reminder = check_step_reminder(&events).expect("legacy reminder");
    assert!(reminder.message.contains("- [pending] old"));
}

#[test]
fn test_checklist_ignores_bad_output() {
    let events = vec![
        make_entry(SessionEvent::UserInput {
            text: "ship".into(),
        }),
        todo_call("c1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c1".into(),
            output: json!({"stdout": "not a checklist"}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
        todo_call("c2", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "c2".into(),
            output: json!(123),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    assert!(latest_checklist(&events).is_none());
}

#[test]
fn test_reminder_tracker_failed_todo() {
    let response = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "t1".into(),
            name: "todo_write".into(),
            input: Value::Null,
        }],
        ..Default::default()
    };
    let tail = vec![todo_call("t1", json!({}))];
    let mut tracker = ChecklistReminder::new();
    tracker.checklist_present = Some(false);
    for _ in 1..TODO_REMINDER_STEPS {
        assert!(
            !tracker.observe_response(&response, &tail),
            "below the interval"
        );
    }
    assert!(
        tracker.observe_response(&response, &tail),
        "failed todo writes must not reset the step count"
    );
}

#[test]
fn test_reminder_tracker_committed_reset() {
    let response = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "t1".into(),
            name: "todo_write".into(),
            input: Value::Null,
        }],
        ..Default::default()
    };
    let tail = vec![
        todo_call("t1", json!({})),
        make_entry(SessionEvent::ToolResult {
            call_id: "t1".into(),
            output: json!({"todos": [], "cleared": false}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        }),
    ];
    let mut tracker = ChecklistReminder::new();
    tracker.steps = TODO_REMINDER_STEPS - 1;
    assert!(!tracker.observe_response(&response, &tail));
    assert_eq!(tracker.steps, 0, "a committed result resets the interval");
    let bash = CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: "b1".into(),
            name: "bash".into(),
            input: Value::Null,
        }],
        ..Default::default()
    };
    for _ in 1..TODO_REMINDER_STEPS {
        assert!(!tracker.observe_response(&bash, &[]));
    }
    assert!(tracker.observe_response(&bash, &[]));
}
