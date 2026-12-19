//! Tests for the assembly-time summary of verbose bash output.

use super::*;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use houyicoder_api::session::SessionLog;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_context::{ContextRecallMode, EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::llm::InputItem;
use houyicoder_session::SessionStore;

use crate::agent::ConversationSearchTool;
use crate::agent::context::turn_group::assemble_model_input;

fn entry(session: SessionId, event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event,
    }
}

fn bash_events(
    session: SessionId,
    call_id: &str,
    command: &str,
    output: &Value,
) -> Vec<SessionLogEntry> {
    vec![
        entry(
            session,
            SessionEvent::UserInput {
                text: "run it".into(),
            },
        ),
        entry(
            session,
            SessionEvent::AssistantMessage {
                text: "running".into(),
                thinking: None,
            },
        ),
        entry(
            session,
            SessionEvent::ToolCall {
                call_id: call_id.into(),
                tool: "bash".into(),
                input: json!({ "command": command }),
            },
        ),
        entry(session, SessionEvent::tool_result(call_id, output.clone())),
    ]
}

fn tool_result_output(items: &[InputItem]) -> &Value {
    items
        .iter()
        .find_map(|item| match item {
            InputItem::ToolResult { output, .. } => Some(output),
            _ => None,
        })
        .expect("tool result item")
}

fn lines_text(lines: usize, width: usize) -> String {
    vec!["x".repeat(width); lines].join("\n")
}

fn success_output(stdout: &str) -> Value {
    json!({ "stdout": stdout, "stderr": "", "exit_code": 0, "success": true })
}

#[test]
fn test_threshold_edges_summarize() {
    let command = json!({ "command": "cargo test" });
    let under = lines_text(50, 79);
    assert_eq!(under.chars().count(), 3_999);
    assert!(
        summarize_tool_result(
            "bash",
            &command,
            &success_output(&under),
            &success_output(&under),
            "c1"
        )
        .is_none(),
        "at the verification limit the output stays whole"
    );
    let over = lines_text(50, 80);
    assert_eq!(over.chars().count(), 4_049);
    let summary = summarize_tool_result(
        "bash",
        &command,
        &success_output(&over),
        &success_output(&over),
        "c1",
    )
    .expect("over the verification limit");
    assert_eq!(summary["summarized"], true);
    assert_eq!(summary["call_id"], "c1");
    assert_eq!(summary["lines"], 50);
    assert_eq!(summary["bytes"], over.len());
    assert_eq!(
        summary["hint"],
        "Full output stored; call conversation_search with call_id \"c1\" to inspect byte ranges"
    );

    let retrieval = json!({ "command": "sed -n '1,200p' f" });
    let under = lines_text(80, 199);
    assert_eq!(under.chars().count(), 15_999);
    assert!(
        summarize_tool_result(
            "bash",
            &retrieval,
            &success_output(&under),
            &success_output(&under),
            "c2"
        )
        .is_none(),
        "a normal retrieval slice stays whole"
    );
    let over = lines_text(80, 200);
    assert_eq!(over.chars().count(), 16_079);
    let summary = summarize_tool_result(
        "bash",
        &retrieval,
        &success_output(&over),
        &success_output(&over),
        "c2",
    )
    .expect("runaway retrieval output");
    assert_eq!(summary["summarized"], true);
    assert_eq!(summary["bytes"], over.len());
}

#[test]
fn test_edges_cover_output() {
    let lines: Vec<String> = (0..100)
        .map(|i| format!("line {i:03} test output payload {}", "x".repeat(20)))
        .collect();
    let stdout = lines.join("\n");
    let output = success_output(&stdout);
    let command = json!({ "command": "cargo test" });
    let summary = summarize_tool_result("bash", &command, &output, &output, "c3").expect("summary");
    assert_eq!(summary["lines"], 100);
    assert_eq!(summary["head"], lines[..10].join("\n"));
    assert_eq!(summary["tail"], lines[75..].join("\n"));
    assert_eq!(summary["exit_code"], 0);
    let shown = summary.to_string();
    assert!(!shown.contains("line 050"), "middle lines are omitted");
    let original = serde_json::to_vec(&output).expect("serialize");
    let compact = serde_json::to_vec(&summary).expect("serialize");
    assert!(
        compact.len() < original.len(),
        "the summary is smaller than the logged output"
    );
}

#[test]
fn test_short_output_stays_whole() {
    let command = json!({ "command": "cargo test" });
    let single = "x".repeat(4_001);
    assert!(
        summarize_tool_result(
            "bash",
            &command,
            &success_output(&single),
            &success_output(&single),
            "c4"
        )
        .is_none(),
        "a single long line is not replaced by an equal copy"
    );
    let thirty = lines_text(30, 134);
    assert!(thirty.chars().count() > 4_000);
    assert!(
        summarize_tool_result(
            "bash",
            &command,
            &success_output(&thirty),
            &success_output(&thirty),
            "c5"
        )
        .is_none(),
        "fewer lines than both edges keep every line, so the output stays whole"
    );
}

#[test]
fn test_long_lines_are_capped() {
    let mut lines: Vec<String> = (0..100)
        .map(|i| format!("line {i:03} payload {}", "x".repeat(30)))
        .collect();
    lines[0] = "h".repeat(1_000);
    lines[99] = "t".repeat(999);
    let stdout = lines.join("\n");
    let output = success_output(&stdout);
    let command = json!({ "command": "cargo test" });
    let summary = summarize_tool_result("bash", &command, &output, &output, "c6").expect("summary");
    let head = summary["head"].as_str().expect("head");
    let tail = summary["tail"].as_str().expect("tail");
    assert_eq!(
        head.lines().next().expect("first head line"),
        format!("{}...", "h".repeat(MAX_EDGE_LINE_CHARS))
    );
    assert_eq!(
        tail.lines().last().expect("last tail line"),
        format!("{}...", "t".repeat(MAX_EDGE_LINE_CHARS))
    );
    let compact = serde_json::to_vec(&summary).expect("serialize");
    let original = serde_json::to_vec(&output).expect("serialize");
    assert!(compact.len() < original.len());
}

#[test]
fn test_failure_keeps_output() {
    let stdout = "failing line\n".repeat(600);
    let command = json!({ "command": "cargo test" });
    let failed = json!({
        "stdout": stdout,
        "stderr": "error: test failed",
        "exit_code": 101,
        "success": false,
    });
    assert!(
        summarize_tool_result("bash", &command, &failed, &failed, "c7").is_none(),
        "a failed command keeps its full output"
    );
    let refused = json!({
        "stdout": stdout,
        "refused": { "by": "hook", "verdict": "block" },
    });
    assert!(
        summarize_tool_result("bash", &command, &refused, &refused, "c8").is_none(),
        "a hook block keeps its full diagnostic"
    );
    let edit = json!({ "stdout": stdout });
    assert!(
        summarize_tool_result("edit", &json!({"path": "f.rs"}), &edit, &edit, "c9").is_none(),
        "an edit result keeps its full change report"
    );
    assert!(
        summarize_tool_result("write", &command, &edit, &edit, "c10").is_none(),
        "a non-bash tool is never summarized"
    );
}

#[test]
fn test_externalized_output_unchanged() {
    let stdout = lines_text(100, 60);
    let stored = json!({ "block_ref": "abc", "bytes": 10_000 });
    let served = success_output(&stdout);
    let command = json!({ "command": "cargo test" });
    assert!(
        summarize_tool_result("bash", &command, &stored, &served, "c11").is_none(),
        "reading the call id returns the marker, not the stored bytes"
    );
}

#[test]
fn test_bounded_output_unchanged() {
    let lines: Vec<String> = (0..100)
        .map(|i| format!("line {i:03} payload {}", "x".repeat(30)))
        .collect();
    let text = format!(
        "{}\n\n{}30KB total). The full output is kept as c12:stdout; read it with conversation_search (results read)\n",
        lines.join("\n"),
        TRUNCATION_NOTE_PREFIX
    );
    let output = success_output(&text);
    let command = json!({ "command": "cargo test" });
    assert!(
        summarize_tool_result("bash", &command, &output, &output, "c12").is_none(),
        "a result already cut by the bash bound keeps its kept-stream note"
    );
}

#[test]
fn test_assembly_is_stable() {
    let session = SessionId::new();
    let lines: Vec<String> = (0..200)
        .map(|i| format!("line {i:03} middle marker {i} output payload"))
        .collect();
    let output = success_output(&lines.join("\n"));
    let events = bash_events(session, "call-shape", "cargo test --workspace", &output);
    let first = assemble_model_input(&events, None);
    let second = assemble_model_input(&events, None);
    assert_eq!(
        serde_json::to_string(&first).expect("serialize"),
        serde_json::to_string(&second).expect("serialize"),
        "repeated assembly produces byte-identical input"
    );
    let summary = tool_result_output(&first);
    assert_eq!(summary["summarized"], true);
    assert_eq!(summary["call_id"], "call-shape");
    assert_eq!(summary["lines"], 200);
    assert!(summary["head"].as_str().expect("head").contains("line 000"));
    assert!(summary["tail"].as_str().expect("tail").contains("line 199"));
    assert!(!summary.to_string().contains("middle marker 100"));
    let SessionEvent::ToolResult { output: logged, .. } = &events[3].event else {
        panic!("logged result");
    };
    assert_eq!(
        logged, &output,
        "the durable tool result stays untouched by assembly"
    );
}

#[tokio::test]
async fn test_summarized_result_recoverable() {
    let session = SessionId::new();
    let lines: Vec<String> = (0..150)
        .map(|i| format!("line {i:03} middle marker {i} output payload"))
        .collect();
    let output = success_output(&lines.join("\n"));
    let full = output.to_string();
    assert!(full.len() < 8_000, "the fixture fits one recovery page");
    let events = bash_events(session, "call-recover", "cargo build", &output);
    let items = assemble_model_input(&events, None);
    let summary = tool_result_output(&items);
    assert_eq!(summary["summarized"], true);
    assert!(!summary.to_string().contains("middle marker 100"));

    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    for event in &events {
        store.append(event.clone()).await.unwrap();
    }
    let log: Arc<dyn SessionLog> = store.clone();
    let tool = ConversationSearchTool::new(log, Arc::new(AtomicU32::new(0)));
    let ctx = ToolCtx::new("recover").with_session(session);
    let answer = tool
        .execute(ctx, json!({ "call_id": "call-recover" }))
        .await
        .expect("recovery call");
    let text = answer["result"]["text"].as_str().expect("text");
    assert_eq!(text, full, "the full stored output comes back unchanged");
    assert_eq!(answer["result"]["total"], full.chars().count());

    let replay = store.replay(session).await.expect("replay");
    let recall = replay
        .iter()
        .find_map(|entry| match &entry.event {
            SessionEvent::ContextRecall {
                mode,
                compacted_matches,
                bytes,
            } => Some((*mode, *compacted_matches, *bytes as usize)),
            _ => None,
        })
        .expect("a context recall is recorded");
    assert_eq!(recall, (ContextRecallMode::Stored, Some(0), text.len()));
}
