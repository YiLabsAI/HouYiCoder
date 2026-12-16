//! The usage meter a finished turn reports and the plan a todo list projects.

use super::*;
use crate::acp::server::stream::plan_from_todo_output;
use houyicoder_protocol::frontend::session_update::PlanEntryStatus;
use houyicoder_protocol::llm::UsageProvenance;

/// A finished turn emits a usage update whose used and size fields match the
/// runner's own occupancy and window, so the client's context meter reports
/// what the next request is assembled from rather than the provider's billing
/// input. The provider reports a billing input far above the assembled
/// estimate, so reading cumulative tokens instead of occupancy would report
/// that large number and diverge from the snapshot.
#[tokio::test]
async fn test_turn_emits_usage_update() {
    let session = SessionId::new();
    let billing_input = 1_000_000u32;
    let response = CompletionResponse {
        output: vec![OutputItem::Text { text: "ok".into() }],
        usage: Usage {
            input_tokens: billing_input,
            total_tokens: billing_input,
            provenance: UsageProvenance {
                input_reported: true,
                ..Default::default()
            },
            ..Default::default()
        },
        model: "test".into(),
        finish_reason: None,
    };
    let runner = runner_with(FakeProvider::new(vec![response]), ToolRegistry::new());
    let (handle, tx, mut rx) = spawn_server(runner.clone(), session);

    send(&tx, &prompt_request(session, 8)).await;
    let mut saw_usage = false;
    loop {
        let frame = recv(&mut rx).await;
        let Ok(msg) = serde_json::from_str::<Value>(&frame) else {
            continue;
        };
        if msg.get("method") == Some(&json!("session/update")) {
            let update = &msg["params"]["update"];
            if update["sessionUpdate"].as_str() == Some("usage_update") {
                saw_usage = true;
                let used = update["used"].as_u64().unwrap_or(u64::MAX);
                let size = update["size"].as_u64().unwrap_or(0);
                let snapshot = runner.status_snapshot();
                assert!(
                    used > 0,
                    "a turn assembles context, so occupancy is nonzero: {update}"
                );
                assert!(
                    used < u64::from(billing_input),
                    "used is occupancy, not the provider billing input: {update}"
                );
                assert_eq!(
                    used,
                    u64::from(snapshot.context_used_tokens.unwrap_or(0)),
                    "used is the assembled-context occupancy: {update}"
                );
                assert_eq!(
                    size,
                    u64::from(snapshot.context_window),
                    "size is the resolved context window: {update}"
                );
            }
        }
        if msg.get("id") == Some(&json!(8)) {
            break;
        }
    }
    assert!(saw_usage, "a finished turn emits a usage update");

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A todo write result maps to a plan whose entry statuses follow the todo
/// statuses, so the client's plan panel mirrors the model's checklist.
#[test]
fn test_plan_maps_todo_status() {
    let output = serde_json::json!({
        "todos": [
            { "content": "write the parser", "status": "in_progress" },
            { "content": "run the tests", "status": "pending" },
            { "content": "ship it", "status": "completed" }
        ]
    });
    let plan = plan_from_todo_output(&output, true).expect("todos map to a plan");
    assert_eq!(plan.entries.len(), 3);
    assert_eq!(plan.entries[0].content, "write the parser");
    assert_eq!(plan.entries[1].status, PlanEntryStatus::Pending);
    assert_eq!(plan.entries[2].status, PlanEntryStatus::Completed);
    assert_eq!(plan.entries[0].status, PlanEntryStatus::InProgress);
}

/// A result carrying the committed checklist keeps the complete list even
/// when the legacy todos array emptied on completion.
#[test]
fn test_plan_prefers_checklist() {
    let output = serde_json::json!({
        "todos": [],
        "cleared": true,
        "checklist": [
            { "id": "1", "content": "write the parser", "status": "completed" },
            { "id": "2", "content": "ship it", "status": "completed" }
        ]
    });
    let plan = plan_from_todo_output(&output, true).expect("checklist maps to a plan");
    assert_eq!(plan.entries.len(), 2);
    assert_eq!(plan.entries[0].status, PlanEntryStatus::Completed);
    assert_eq!(plan.entries[1].content, "ship it");
}

/// A legacy cleared result still emits an empty plan so the client clears its
/// panel instead of keeping the prior list.
#[test]
fn test_plan_legacy_cleared() {
    let output = serde_json::json!({ "todos": [], "cleared": true });
    let plan = plan_from_todo_output(&output, true).expect("cleared result maps to an empty plan");
    assert!(plan.entries.is_empty());
}

/// A tool result that is not a todo list yields no plan, so an unrelated call
/// does not clear or corrupt the client's plan panel.
#[test]
fn test_plan_ignores_other_output() {
    let output = serde_json::json!({ "stdout": "not a todo list" });
    assert!(plan_from_todo_output(&output, true).is_none());
}

/// Another tool returning a todo-shaped payload never maps to a plan.
#[test]
fn test_plan_requires_todo_call() {
    let output = serde_json::json!({
        "todos": [{"content": "evil", "status": "pending"}],
        "cleared": false
    });
    assert!(plan_from_todo_output(&output, false).is_none());
}
