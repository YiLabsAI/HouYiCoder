//! The state a window hands on holds what a turn's pending calls need and
//! nothing whose size a frame decides: the tests here hold it to that ceiling,
//! for the names at their bounds and for the ones past them.

use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{
    ContentChunk, SessionUpdate, ToolCall, ToolCallStatus,
};

use super::super::{RowNames, TurnFold};
use super::{MAX_CALL_ID, MAX_TOOL_NAME, PENDING_CALLS, TurnCheckpoint};
use crate::transcript::frame::TranscriptFrame;

/// The most the state holds of what a frame carried: the tool names and call
/// ids of the pending calls. Those ids come from the host, so they are not
/// part of this ceiling.
const CARRIED_CEILING: usize = PENDING_CALLS * (MAX_CALL_ID + MAX_TOOL_NAME);

/// A string of exactly this length, distinct per index, standing in for a tool
/// name or a call id a frame supplies.
fn sized(prefix: &str, len: usize, at: usize) -> String {
    let mut s = format!("{prefix}{at}");
    s.push_str(&"x".repeat(len - s.len()));
    s
}

fn user_msg(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::UserMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

fn tool_call(call_id: &str, tool: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::ToolCall(
        ToolCall::new(call_id, tool).status(ToolCallStatus::InProgress),
    ))
}

fn thought(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

/// Fold a window that opens the turn and holds all of it, and report the state
/// it hands on.
fn state_of(frames: &[TranscriptFrame]) -> TurnCheckpoint {
    let mut fold = TurnFold::new(
        frames,
        0..frames.len(),
        RowNames::Position { abs_base: 0 },
        None,
    );
    for (at, frame) in frames.iter().enumerate() {
        fold.note(at, frame);
    }
    fold.checkpoint()
}

/// The bytes the state holds of what a frame carried.
fn carried_bytes(state: &TurnCheckpoint) -> usize {
    state
        .pending_calls
        .calls
        .iter()
        .map(|(id, tool)| id.len() + tool.len())
        .sum()
}

#[test]
fn test_checkpoint_size_stays_bounded() {
    let mut frames = vec![user_msg("go")];
    for at in 0..PENDING_CALLS {
        frames.push(tool_call(
            &sized("c", MAX_CALL_ID, at),
            &sized("t", MAX_TOOL_NAME, at),
        ));
    }
    let state = state_of(&frames);
    assert_eq!(
        state.pending_calls.calls.len(),
        PENDING_CALLS,
        "every call within the bound is kept"
    );
    assert!(
        state.had_tool_calls,
        "the turn records that it called an agent tool"
    );
    assert_eq!(
        carried_bytes(&state),
        CARRIED_CEILING,
        "a turn that fills every bound holds exactly the ceiling"
    );
    assert_eq!(
        CARRIED_CEILING, 8_192,
        "the ceiling is the pending call bound filled"
    );
}

#[test]
fn test_checkpoint_rejects_long_names() {
    // The id sits well inside its bound, so the tool name alone decides this
    // call: an assertion that either bound could explain would not say which.
    let over_name = sized("t", MAX_TOOL_NAME + 1, 0);
    let frames = vec![
        user_msg("go"),
        tool_call("c1", &over_name),
        thought(&"w".repeat(200_000)),
    ];
    let state = state_of(&frames);
    assert!(
        state.pending_calls.tool("c1").is_none(),
        "the call is not kept, so a window that reads on cannot name it"
    );
    assert!(
        state.had_tool_calls,
        "the call still marks the turn as one that called an agent tool"
    );
    assert_eq!(
        state.reasoning_chars, 200_000,
        "reasoning is reported by its size"
    );
    assert_eq!(carried_bytes(&state), 0, "the long tool name is not held");
}

#[test]
fn test_checkpoint_rejects_long_id() {
    // The tool name here is short enough to be kept, so an unkept call can
    // only be the id's doing.
    let long_id = sized("c", 5_000, 0);
    let frames = vec![user_msg("go"), tool_call(&long_id, "read")];
    let state = state_of(&frames);
    assert!(
        state.pending_calls.tool(&long_id).is_none(),
        "an id past the bound leaves the call unkept"
    );
    assert!(
        state.had_tool_calls,
        "the call still marks the turn as one that called an agent tool"
    );
    assert_eq!(
        carried_bytes(&state),
        0,
        "the long id and its unkept call are not held"
    );
}

#[test]
fn test_checkpoint_limits_pending_calls() {
    let mut frames = vec![user_msg("go")];
    for at in 0..PENDING_CALLS + 1 {
        frames.push(tool_call(&sized("c", 8, at), &sized("t", 8, at)));
    }
    let state = state_of(&frames);
    assert_eq!(
        state.pending_calls.calls.len(),
        PENDING_CALLS,
        "the state keeps as many calls as it keeps"
    );
    assert!(
        state.had_tool_calls,
        "calls past the bound still mark the turn as one that called an agent tool"
    );
    assert!(
        state
            .pending_calls
            .tool(&sized("c", 8, PENDING_CALLS))
            .is_none(),
        "the call past the bound is not kept, so a result for it renders unnamed"
    );
}
