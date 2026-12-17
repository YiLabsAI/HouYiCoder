use super::inbound::frame_log_msg;
use crate::agent_message::{ServerEvent, ServerResponse, SessionMessage};
use crate::records::TranscriptLine;
use crate::state::App;
use crate::state::Pane;
use crate::state::enums::LiveBlock;
use crate::test_harness::{live_session, wait_for_request};
use crate::transcript::frame::TranscriptFrame;
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::FrontendRequest;
use houyicoder_protocol::frontend::memory::{
    MemoryChange, MemoryChangeCausality, MemoryChangeId, MemoryChangeOrigin, MemoryChangeScope,
    MemoryOperation,
};
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::run::RunOutcome;
use houyicoder_protocol::frontend::run::RunResult;
use houyicoder_protocol::frontend::run::StopReason;
use houyicoder_protocol::frontend::session_update::{
    SessionUpdate, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use houyicoder_protocol::frontend::skills::SkillEntry;
use houyicoder_protocol::llm::Usage;
use houyicoder_protocol::mcp::{McpConfigScope, McpConnectionState, McpServerStatusView};

#[path = "tests/frames.rs"]
mod frames;
#[path = "tests/model.rs"]
mod model;
#[path = "tests/panels.rs"]
mod panels;
mod shell;
mod subagent_finished;
#[path = "tests/subagent_fold.rs"]
mod subagent_fold;
#[path = "tests/subagent_render.rs"]
mod subagent_render;
mod tasks;
#[path = "tests/teammate_esc.rs"]
mod teammate_esc;
#[path = "tests/teammate_view.rs"]
mod teammate_view;
#[path = "tests/worktree.rs"]
mod worktree;

/// An invocable user skill, so a pane test needs only a name to build the
/// list row it acts on.
fn skill_entry(name: &str) -> SkillEntry {
    SkillEntry {
        name: name.into(),
        description: "a skill".into(),
        origin: "user".into(),
        invocable: true,
        body_token_estimate: 12,
        user_invocable: true,
        usage: None,
    }
}

fn tool_call_frame(id: &str, title: &str, status: ToolCallStatus) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::ToolCall(
        ToolCall::new(id, title).status(status),
    ))
}

fn tool_done_frame(id: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
    )))
}

fn done_msg() -> SessionMessage {
    done_msg_for(&RequestId(1))
}

fn done_msg_for(req: &RequestId) -> SessionMessage {
    SessionMessage::Response {
        request: *req,
        response: ServerResponse::Done {
            result: Ok(RunResult {
                outcome: RunOutcome::FinalOutput {
                    content: vec![ContentBlock::Text { text: "ok".into() }],
                },
                usage: Usage::default(),
                turns: 1,
                stop_reason: StopReason::EndTurn,
            }),
        },
    }
}

fn todo_call_frame() -> TranscriptFrame {
    let mut call = ToolCall::new("todo_1", "todo_write");
    call.raw_input = Some(serde_json::json!({"todos": []}));
    TranscriptFrame::Session(SessionUpdate::ToolCall(call))
}

fn todo_frame(items: &[(&str, &str)]) -> TranscriptFrame {
    let entries: Vec<serde_json::Value> = items
        .iter()
        .enumerate()
        .map(|(i, (content, status))| {
            serde_json::json!({"id": (i + 1).to_string(), "content": content, "status": status})
        })
        .collect();
    let all_done = items.iter().all(|(_, status)| *status == "completed");
    let result = serde_json::json!({
        "todos": if all_done { Vec::new() } else { entries.clone() },
        "old_todos": [],
        "checklist": entries,
        "cleared": all_done,
    });
    TranscriptFrame::Session(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        "todo_1",
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .raw_output(result),
    )))
}

fn pump_todo_frames(app: &mut App, items: &[(&str, &str)]) {
    for frame in [todo_call_frame(), todo_frame(items)] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
}

/// A memory-change broadcast while the /memory pane is open refreshes the list
/// over the wire so the pane reflects the new entries.
#[test]
fn test_memory_change_refreshes_pane() {
    let (mut app, events) = live_session();
    app.ui.navigation.pane = Pane::Memory;
    app.handle_agent_message(SessionMessage::Event(ServerEvent::MemoryChanged {
        id: MemoryChangeId("change-1".into()),
        origin: MemoryChangeOrigin::PrimaryAgent,
        causality: MemoryChangeCausality::ThisTurn,
        changes: vec![MemoryChange {
            key: "alpha".into(),
            operation: MemoryOperation::Created,
            scope: MemoryChangeScope::Auto,
        }],
    }));
    let req = wait_for_request(&events, |p| matches!(p, FrontendRequest::MemoryList));
    assert_eq!(req.req_id.0, 0, "first request on a fresh session");
}

/// A memory change is a permanent event, so the transcript always records the
/// notice — whether or not the /memory pane is open. With the pane open the
/// notice lands and the pane also refreshes; with the pane closed the notice
/// lands alone. Dedup keeps the same change id from writing twice.
#[test]
fn test_open_pane_keeps_notice() {
    let (mut app, events) = live_session();
    app.ui.navigation.pane = Pane::Memory;
    app.handle_agent_message(SessionMessage::Event(ServerEvent::MemoryChanged {
        id: MemoryChangeId("c1".into()),
        origin: MemoryChangeOrigin::PrimaryAgent,
        causality: MemoryChangeCausality::ThisTurn,
        changes: vec![MemoryChange {
            key: "k".into(),
            operation: MemoryOperation::Created,
            scope: MemoryChangeScope::Auto,
        }],
    }));
    let open_lines = app
        .sessions
        .current
        .transcript
        .iter()
        .filter(|l| matches!(l, TranscriptLine::System(t) if t.contains("Memory")))
        .count();
    assert_eq!(open_lines, 1, "an open pane still records the notice");
    let _req = wait_for_request(&events, |p| matches!(p, FrontendRequest::MemoryList));

    app.ui.navigation.pane = Pane::Transcript;
    app.handle_agent_message(SessionMessage::Event(ServerEvent::MemoryChanged {
        id: MemoryChangeId("c2".into()),
        origin: MemoryChangeOrigin::PrimaryAgent,
        causality: MemoryChangeCausality::ThisTurn,
        changes: vec![MemoryChange {
            key: "k2".into(),
            operation: MemoryOperation::Created,
            scope: MemoryChangeScope::Auto,
        }],
    }));
    let closed_lines = app
        .sessions
        .current
        .transcript
        .iter()
        .filter(|l| matches!(l, TranscriptLine::System(t) if t.contains("Memory")))
        .count();
    assert_eq!(closed_lines, 2, "a closed pane also lands the notice");
}

mod subagent_fetch;

/// Compaction frames stamp the compaction's own start once and clear it when
/// compaction ends; a repeated active frame keeps the first timestamp.
#[test]
fn test_compacting_state_clock() {
    let (mut app, _events) = live_session();
    app.start_run_for_test(0);
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Compacting {
        active: true,
        pre_tokens: 433_900,
    }));
    let first = app
        .run_progress()
        .expect("active run")
        .compacting
        .expect("compaction recorded");
    assert_eq!(first.pre_tokens, 433_900);
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Compacting {
        active: true,
        pre_tokens: 1,
    }));
    let repeated = app
        .run_progress()
        .expect("active run")
        .compacting
        .expect("still compacting");
    assert_eq!(
        repeated.started_at, first.started_at,
        "a repeated active frame keeps the original start"
    );
    assert_eq!(repeated.pre_tokens, 433_900);
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Compacting {
        active: false,
        pre_tokens: 0,
    }));
    assert!(
        app.run_progress().expect("active run").compacting.is_none(),
        "an inactive frame clears the compaction state"
    );
}

/// A tool call's arguments stream for as long as the model takes to write
/// them, which for a large file is many seconds. Each fragment must refresh
/// the stall clock and count toward the token estimate; without that the row
/// reads the busy stretch as a stalled turn and the meter freezes.
#[test]
fn test_tool_input_delta_live() {
    let (mut app, _events) = live_session();
    app.start_run_for_test(0);
    app.handle_agent_message(SessionMessage::Event(ServerEvent::ToolInputDelta {
        text: "{\"path\":\"a.rs\"}".into(),
    }));
    let p = app.run_progress_mut().expect("active run");
    assert!(
        p.last_delta_at.is_some(),
        "a streamed argument fragment refreshes the stall clock"
    );
    assert_eq!(
        p.live_tool_input_chars,
        "{\"path\":\"a.rs\"}".chars().count(),
        "the fragment counts toward the token estimate"
    );
    assert_eq!(
        p.live_block,
        LiveBlock::Responding,
        "the verb reads Working while a call is being written"
    );
}
