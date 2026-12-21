//! The transcript item a session log entry contributes and its turn listing
//! row index, shared by the conversation recall tool and compaction hints.

use std::borrow::Cow;

use crate::agent::skill_body::frame_untrusted_body;
use houyicoder_context::{EventId, SessionEvent, SessionLogEntry};

/// Turn listing row index for an event, or None when it produces no row.
pub(crate) fn turn_row_index(events: &[SessionLogEntry], target: EventId) -> Option<usize> {
    let mut index = 0;
    for entry in events {
        if transcript_item(entry).is_some() {
            if entry.id == target {
                return Some(index);
            }
            index += 1;
        } else if entry.id == target {
            return None;
        }
    }
    None
}

/// The label and text one event contributes to the search view: the label
/// its hit or turn row renders under, and the text the search reads. Both come
/// from one exhaustive match, so a label can never disagree with the text it
/// names, and an event added later cannot enter the listing under a wildcard
/// label with nothing behind it. The text is borrowed where the event already
/// holds it, and built for the two that always compose one: a tool call
/// renders its input and a tool result renders its output. An assistant
/// message builds one only when it joins non-empty thinking.
///
/// An untrusted skill body enters framed by the same wrapper the assembled
/// context gives it, so the model reads one shape of text whichever path
/// serves it. The wrapper's words join the searchable text: a query on the
/// marker matches every untrusted body, and a query on the body's own words
/// still returns its snippet inside the frame.
///
/// None for events with nothing to recall. Deltas are subsumed by the
/// authoritative message; usage, boundaries, permission, worktree, and turn
/// markers are run bookkeeping. Child-completion notices, subagent return
/// summaries, and hook reasons also carry text, and are left out on purpose:
/// they are notices about the run rather than turns of the conversation.
pub(crate) fn transcript_item(event: &SessionLogEntry) -> Option<(&'static str, Cow<'_, str>)> {
    let (role, text): (&'static str, Cow<'_, str>) = match &event.event {
        SessionEvent::UserInput { text }
        | SessionEvent::MidTurnInput { text, .. }
        | SessionEvent::MetaUser { text } => ("User", Cow::Borrowed(text.as_str())),
        SessionEvent::MemoryRecall { text, .. } => ("Memory", Cow::Borrowed(text.as_str())),
        SessionEvent::SkillListing { text, .. } => ("Skill", Cow::Borrowed(text.as_str())),
        SessionEvent::SkillBody {
            skill_name,
            content,
            untrusted,
            ..
        } => (
            "Skill",
            if *untrusted {
                Cow::Owned(frame_untrusted_body(skill_name, content, true))
            } else {
                Cow::Borrowed(content.as_str())
            },
        ),
        SessionEvent::AssistantMessage { text, thinking } => (
            "Assistant",
            match thinking.as_deref().filter(|t| !t.is_empty()) {
                Some(t) if text.is_empty() => Cow::Borrowed(t),
                Some(t) => Cow::Owned(format!("{text}\n{t}")),
                None => Cow::Borrowed(text.as_str()),
            },
        ),
        SessionEvent::ToolCall {
            call_id,
            tool,
            input,
        } => ("Assistant", Cow::Owned(format!("[{tool}] {call_id}\n{input}"))),
        // The call id joins the searchable text, so a folded stub's hint can
        // name it and the model can find the call by that name.
        SessionEvent::ToolResult {
            call_id, output, ..
        } => ("Tool", Cow::Owned(format!("[{call_id}] {output}"))),
        SessionEvent::Reasoning { text } => ("Reasoning", Cow::Borrowed(text.as_str())),
        SessionEvent::Summary { text } => ("Summary", Cow::Borrowed(text.as_str())),
        SessionEvent::RewardObservation { .. }
        | SessionEvent::Unknown
        | SessionEvent::AssistantTextDelta { .. }
        | SessionEvent::CompactionBoundary { .. }
        | SessionEvent::CacheBreak { .. }
        | SessionEvent::ContextRecall { .. }
        | SessionEvent::PermissionAsked { .. }
        | SessionEvent::PermissionDecision { .. }
        | SessionEvent::TurnStarted { .. }
        | SessionEvent::TurnUsage { .. }
        | SessionEvent::PromptFingerprint(_)
        | SessionEvent::HookSignal { .. }
        | SessionEvent::TurnAborted { .. }
        | SessionEvent::TruncationVerdict { .. }
        | SessionEvent::WorktreeEnter { .. }
        | SessionEvent::WorktreeExit { .. }
        | SessionEvent::SubagentSpawn { .. }
        | SessionEvent::SubagentReturn { .. }
        | SessionEvent::ChildDelegated { .. }
        | SessionEvent::RunCompleted { .. }
        | SessionEvent::NotificationInjected { .. }
        | SessionEvent::ModelStepTiming { .. }
        | SessionEvent::CacheDecisions { .. }
        | SessionEvent::PayloadFolds { .. }
        | SessionEvent::CasModelView { .. }
        | SessionEvent::CasRead { .. }
        // A recap is a summary the host wrote about the run, not a turn of
        // it; it is also excluded from model context, so recalling it as
        // conversation would feed the model its own second-hand account.
        | SessionEvent::RecapAttempt { .. }
        | SessionEvent::AwayRecap { .. }
        | SessionEvent::ContextCleared { .. } => return None,
    };
    if text.is_empty() {
        None
    } else {
        Some((role, text))
    }
}
