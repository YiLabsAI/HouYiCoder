//! Coalescing of transcript derivations across a burst of frames and
//! streaming updates handled in one poll.

use super::*;
use houyicoder_protocol::frontend::completion::CompletionStatus;
use houyicoder_protocol::frontend::memory::{
    MemoryChangeCausality, MemoryChangeId, MemoryChangeOrigin,
};
use houyicoder_protocol::frontend::session_update::{
    SessionUpdate, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};

fn tool_call(id: &str, tool: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::ToolCall(
        ToolCall::new(id, tool).status(ToolCallStatus::InProgress),
    ))
}

fn tool_done_frame(id: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
    )))
}

/// A burst of frames with streaming updates between them derives the
/// transcript once. Each update in the burst writes live-run state only, so
/// none of them forces a derivation; the durable frames still land in their
/// order, the tool ticker still sees its progress, and the assistant text a
/// commit retires is cleared even though a delta wrote it inside the burst.
#[test]
fn test_burst_derives_once() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    app.start_run_for_test(1);
    let send =
        |message: SessionMessage| tx.send(message).expect("the connection receiver is alive");
    let frame =
        |frame: TranscriptFrame| send(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    frame(tool_call("c1", "bash"));
    frame(tool_call("c2", "bash"));
    send(SessionMessage::Event(ServerEvent::ToolProgress {
        call_id: "c2".into(),
        elapsed_secs: 5,
        timeout_secs: None,
        tail: vec!["building".into()],
    }));
    send(SessionMessage::Event(ServerEvent::Delta {
        text: "streaming".into(),
    }));
    frame(tool_done_frame("c1"));
    send(SessionMessage::Event(ServerEvent::AgentStatus {
        agent_id: "child".into(),
        subagent_type: "explore".into(),
        description: "scanning".into(),
        backend: None,
        foreground: false,
        turn: 1,
        tokens: 0,
        tool_uses: 0,
        last_activity: None,
        completed: None,
    }));
    frame(agent_msg("answer"));

    let before = app.sessions.current.transcript.revision();
    app.poll_agent();
    let derivations = app.sessions.current.transcript.revision() - before;

    assert_eq!(derivations, 1, "one burst costs one derivation");
    let p = app.run_progress().expect("the run is live");
    assert_eq!(
        p.tools.tick("c2").map(|t| t.elapsed_secs),
        Some(5),
        "the tick between the frames still reached its call"
    );
    assert!(p.tools.is_running("c2"), "the second call is still running");
    assert!(!p.tools.is_running("c1"), "the finished call left the set");
    assert!(
        p.live_assistant_text.is_empty(),
        "the committed message retires the streamed text"
    );
}
/// The stale mark is set by frame inbound and cleared by the derivation, so a
/// reader between the two sees the rows as behind the log. The poll's final
/// derivation leaves it clear: only a later frame can set it again.
#[test]
fn test_stale_clears_after_derive() {
    let (_tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    app.start_run_for_test(1);
    app.push_frames(iter::once(agent_msg("first").into()));
    assert!(
        app.sessions.current.transcript.stale_rows().is_set(),
        "inbound marks the rows behind the log"
    );
    let before = app.sessions.current.transcript.revision();
    app.flush_pending_rebuild();
    assert!(
        !app.sessions.current.transcript.stale_rows().is_set(),
        "the derivation clears the mark"
    );
    assert_eq!(
        app.sessions.current.transcript.revision() - before,
        1,
        "the derivation ran once for the frames it consumed"
    );
    app.flush_pending_rebuild();
    assert_eq!(
        app.sessions.current.transcript.revision() - before,
        1,
        "a flush with nothing pending derives nothing"
    );
}

/// A message lands between the two frames around it even when the derivation
/// is deferred to the end of the poll: the fetched order is the order the rows
/// keep. This is an end-state smoke check; the load-bearing guard for a
/// pending burst is the child-transcript fill, which has no rebuild fallback.
#[test]
fn test_message_sees_current_rows() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    app.start_run_for_test(1);
    let send =
        |message: SessionMessage| tx.send(message).expect("the connection receiver is alive");
    send(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("answer").into(),
    )));
    send(SessionMessage::Event(ServerEvent::MemoryChanged {
        id: MemoryChangeId("m1".into()),
        origin: MemoryChangeOrigin::PrimaryAgent,
        causality: MemoryChangeCausality::ThisTurn,
        changes: Vec::new(),
    }));
    send(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("more").into(),
    )));

    app.poll_agent();

    let lines: Vec<String> = app
        .sessions
        .current
        .transcript
        .iter()
        .map(|line| format!("{line:?}"))
        .collect();
    let answer = lines
        .iter()
        .position(|l| l.contains("answer"))
        .expect("the frame ahead of the message derives");
    let more = lines
        .iter()
        .position(|l| l.contains("more"))
        .expect("the frame after the message derives too");
    assert!(
        answer < more,
        "the frames keep their order across the message: {lines:?}"
    );
}

/// A finishing status raises its row against rows derived through the frames
/// ahead of it, so the frame and the finished row both survive in order even
/// though the status arrived before the poll ended.
#[test]
fn test_finished_row_keeps_order() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    app.start_run_for_test(1);
    let send =
        |message: SessionMessage| tx.send(message).expect("the connection receiver is alive");
    send(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("working").into(),
    )));
    send(SessionMessage::Event(ServerEvent::AgentStatus {
        agent_id: "child".into(),
        subagent_type: "explore".into(),
        description: "scanning".into(),
        backend: None,
        foreground: false,
        turn: 2,
        tokens: 5,
        tool_uses: 1,
        last_activity: None,
        completed: Some(CompletionStatus::Completed),
    }));

    app.poll_agent();

    let lines: Vec<String> = app
        .sessions
        .current
        .transcript
        .iter()
        .map(|line| format!("{line:?}"))
        .collect();
    let working = lines
        .iter()
        .position(|l| l.contains("working"))
        .expect("the frame ahead of the status derives");
    let finished = lines
        .iter()
        .position(|l| l.contains("SubagentFinished"))
        .expect("the finished row lands");
    assert!(
        working < finished,
        "the finished row follows the frame it came behind: {lines:?}"
    );
}

/// A child transcript fetched in the same poll as the frame that raises its
/// Subagent line still finds that line. The fill swaps the child rows into the
/// line in place and has no rebuild fallback, so a pending frame that had not
/// derived would leave the fetch with nothing to fill and drop the rows.
#[test]
fn test_child_fill_finds_line() {
    let (tx, rx) = mpsc::channel::<SessionMessage>();
    let mut app = composition::app();
    app.sessions.current.transcript.reset();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    app.start_run_for_test(1);
    let send =
        |message: SessionMessage| tx.send(message).expect("the connection receiver is alive");
    send(SessionMessage::Event(ServerEvent::Frame(
        TranscriptFrame::Session(SessionUpdate::ToolCall(
            ToolCall::new("ag1", "agent")
                .status(ToolCallStatus::Completed)
                .raw_input(serde_json::json!({ "subagent_type": "explore" })),
        ))
        .into(),
    )));
    send(SessionMessage::Event(ServerEvent::Frame(
        TranscriptFrame::Session(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            "ag1",
            ToolCallUpdateFields::new()
                .raw_output(serde_json::json!({ "agentId": "c1", "content": "found auth" })),
        )))
        .into(),
    )));
    send(SessionMessage::Response {
        request: RequestId(15),
        response: ServerResponse::ChildTranscript {
            child_sid: "c1".into(),
            frames: vec![TranscriptFrame::Session(SessionUpdate::AgentMessageChunk(
                ContentChunk::new(ContentBlock::Text {
                    text: "child reply".into(),
                }),
            ))],
        },
    });

    app.poll_agent();

    let filled = app
        .sessions
        .current
        .transcript
        .iter()
        .find_map(|line| match line {
            TranscriptLine::Subagent {
                child_sid,
                folded_transcript,
                ..
            } if child_sid == "c1" => Some(folded_transcript.clone()),
            _ => None,
        });
    let folded = filled.expect("the fetched child fills its Subagent line");
    assert!(
        folded
            .iter()
            .any(|line| format!("{line:?}").contains("child reply")),
        "the fetched rows reach the line the pending frame raised: {folded:?}"
    );
}
