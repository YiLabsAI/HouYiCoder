//! Closing events for a stream that ended without a provider finish reason.

use houyicoder_protocol::llm::{LlmEvent, Usage};

use super::tool_calls::{ToolCallAccum, finalize_tool_calls};

/// Decide the finish reason for a stream that ended without an explicit
/// finish_reason from the provider, an abnormal close. Any text in flight or
/// any accumulated or open tool call marks a mid-generation cut, so the
/// reason is length and the engine's length recovery runs instead of silently
/// accepting a truncated reply. Only an empty close with no tool activity is
/// stop.
fn abnormal_close_reason(text_started: bool, tool_activity: bool) -> &'static str {
    if text_started || tool_activity {
        "length"
    } else {
        "stop"
    }
}

/// The open blocks and tool activity observed when an abnormal stream end
/// arrives without an explicit finish_reason.
pub(crate) struct AbnormalClose {
    pub(crate) reasoning_started: bool,
    pub(crate) text_started: bool,
    pub(crate) open_tool_inputs: bool,
}

/// Build the closing events for an abnormal stream end (the byte stream ended
/// without an explicit finish_reason from the provider). Closes any open
/// reasoning or text block, finalizes accumulated tool calls, and emits
/// StepFinish plus Finish whose reason is length when text or tool input was
/// in flight, or stop when the close was empty. Pure so the close-gracefully
/// path is unit-testable without a mock SSE server (the stream body is
/// HTTP-bound).
pub(crate) fn abnormal_close_events(
    close: AbnormalClose,
    tool_calls: Vec<ToolCallAccum>,
    final_usage: Option<Usage>,
) -> Vec<LlmEvent> {
    let AbnormalClose {
        reasoning_started,
        text_started,
        open_tool_inputs,
    } = close;
    let mut events = Vec::new();
    if reasoning_started {
        events.push(LlmEvent::ReasoningEnd {
            id: "reason-0".into(),
        });
    }
    if text_started {
        events.push(LlmEvent::TextEnd {
            id: "text-0".into(),
        });
    }
    let tool_activity = open_tool_inputs || !tool_calls.is_empty();
    events.extend(finalize_tool_calls(tool_calls));
    let reason = abnormal_close_reason(text_started, tool_activity);
    events.push(LlmEvent::StepFinish {
        index: 0,
        reason: reason.into(),
        usage: final_usage.clone(),
    });
    events.push(LlmEvent::Finish {
        reason: reason.into(),
        usage: final_usage,
    });
    events
}
