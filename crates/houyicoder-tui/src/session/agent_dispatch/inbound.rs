//! Frame inbound: what a durable frame does to session state on arrival, and
//! when the rows are derived from the frames that arrived.
//!
//! Frames and live-run updates arrive interleaved. Deriving the rows per
//! frame would recompute the same transcript many times per poll, so inbound
//! records the frames and marks the rows behind the log, and one derivation
//! runs when a reader needs the rows or the burst ends.

use std::time::Instant;

use crate::agent_message::ServerEvent;
use crate::state::App;
use crate::state::enums::LiveBlock;
use crate::transcript::SequencedFrame;
use crate::transcript::frame::TranscriptFrame;
use crate::transcript::frame::payload::chunk_text;
use houyicoder_protocol::frontend::session_update::{SessionUpdate, ToolCallStatus};

impl App {
    /// Append a durable frame batch without deriving rows yet, and record that
    /// the transcript is behind the log. Returns whether any frame entered.
    /// A caller that interleaves frames with streaming updates pushes through
    /// this and flushes once, so the burst pays one derivation rather than one
    /// per frame; a caller that is done with the log flushes right after.
    pub(crate) fn push_frames(&mut self, frames: impl IntoIterator<Item = SequencedFrame>) -> bool {
        let mut any = false;
        let mut assistant_committed = false;
        for sequenced in frames {
            let frame = sequenced.frame();
            if let Some(msg) = frame_log_msg(frame) {
                tracing::debug!(msg);
            }
            assistant_committed |= matches!(
                frame,
                TranscriptFrame::Session(SessionUpdate::AgentMessageChunk(_))
            );
            // A server user message replaces the tentative echo the frontend
            // raised when it submitted: drop that echo so the row renders once
            // from the server frame. This is the one place that knows the
            // server user message is arriving, so push_frame stays a pure
            // append and the streaming token / tool-update hot path pays
            // nothing for echo bookkeeping.
            if let TranscriptFrame::Session(SessionUpdate::UserMessageChunk(chunk)) = frame {
                let transcript = &mut self.sessions.current.transcript;
                transcript.drop_trailing_echo(chunk_text(chunk));
            }
            self.track_running_tool(frame);
            if let TranscriptFrame::Session(update) = frame {
                self.sessions.current.todos.observe(update);
            }
            self.sessions.current.transcript.push_frame(sequenced);
            any = true;
        }
        if any {
            if assistant_committed && let Some(p) = self.run_progress_mut() {
                p.live_assistant_text.clear();
                p.live_active = false;
            }
            self.sessions.current.transcript.stale_rows().mark();
        }
        any
    }

    /// Derive the rows for everything pushed since the last derivation, if
    /// anything is pending. Readers of derived rows call this first; a caller
    /// with nothing pending pays one flag test.
    pub(crate) fn flush_pending_rebuild(&mut self) {
        if !self.sessions.current.transcript.stale_rows().take() {
            return;
        }
        self.rebuild_transcript();
    }

    /// Maintain the running-tools set from a live frame: a ToolCall frame
    /// marks its call id running; a ToolCallUpdate with a terminal status
    /// (completed or failed) finishes it. Non-tool frames are ignored. The set
    /// drives the spinner's tool-use pulse and the stall-gradient exemption.
    /// Finishing a tool also resets the stall clock: last_delta_at is stale
    /// from before the tool ran, and without a fresh grace period the spinner
    /// would snap red the moment the exemption lifts.
    fn track_running_tool(&mut self, frame: &TranscriptFrame) {
        let TranscriptFrame::Session(update) = frame else {
            return;
        };
        match update {
            SessionUpdate::ToolCall(call) => match call.status {
                ToolCallStatus::Completed | ToolCallStatus::Failed => {
                    self.finish_tool(&call.tool_call_id.0);
                }
                _ => {
                    if let Some(p) = self.run_progress_mut() {
                        p.tools.begin(call.tool_call_id.0.clone());
                        // A tool is now running: the active streaming block is no
                        // longer reasoning, so the spinner verb must read Working
                        // (not stay Thinking from the last reasoning delta).
                        p.live_block = LiveBlock::Responding;
                    }
                }
            },
            SessionUpdate::ToolCallUpdate(upd)
                if matches!(
                    upd.fields.status,
                    Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
                ) =>
            {
                self.finish_tool(&upd.tool_call_id.0);
            }
            _ => {}
        }
    }

    /// Remove a finished tool call from the running set. On an actual removal the
    /// stall clock resets: last_delta_at is stale from before the tool ran,
    /// and without a fresh grace period the spinner would snap red the moment
    /// the tool-runtime stall exemption lifts.
    fn finish_tool(&mut self, call_id: &str) {
        let Some(p) = self.run_progress_mut() else {
            return;
        };
        // The clock is reset whether or not this run was tracking the call.
        // A terminal frame for a call the run never saw still marks the end of
        // a tool, and the silence that follows it is the wait for the next
        // reply to start — the stretch a stale clock would paint as a stall.
        p.tools.finish(call_id);
        p.last_delta_at = Some(Instant::now());
    }
}

/// Whether an event writes only live-run state, leaving the derived rows
/// untouched. Such an event neither reads a row nor changes one, so it can
/// arrive between two frames without forcing the pending derivation out. A
/// status that ends a child is the exception: it raises a finished-child row,
/// so it reads the log and must see it current.
pub(super) fn streams_no_derived_rows(event: &ServerEvent) -> bool {
    match event {
        ServerEvent::Delta { .. }
        | ServerEvent::ReasoningDelta { .. }
        | ServerEvent::ToolInputDelta { .. }
        | ServerEvent::ToolProgress { .. }
        | ServerEvent::BackgroundTaskChanged { .. }
        | ServerEvent::NotificationsPending { .. } => true,
        ServerEvent::AgentStatus { completed, .. } => completed.is_none(),
        _ => false,
    }
}

/// Describe a tool frame for diagnostic logging without recording payload
/// contents. Call frames include identity; result frames include output shape.
pub(super) fn frame_log_msg(frame: &TranscriptFrame) -> Option<String> {
    let TranscriptFrame::Session(update) = frame else {
        return None;
    };
    match update {
        SessionUpdate::ToolCall(tc) => {
            Some(format!("call id={} tool={}", tc.tool_call_id.0, tc.title))
        }
        SessionUpdate::ToolCallUpdate(upd) => {
            let id = &upd.tool_call_id.0;
            let shape = match upd.fields.raw_output.as_ref() {
                Some(o) => {
                    if o.get("diff").is_some() {
                        "diff"
                    } else if o.get("content").is_some() {
                        "content"
                    } else if o.get("error").is_some() {
                        "error"
                    } else if o.get("files").is_some() || o.get("num_files").is_some() {
                        "files"
                    } else if o.get("stdout").is_some() {
                        "stdout"
                    } else {
                        "other"
                    }
                }
                None => "status",
            };
            Some(format!("result id={id} shape={shape}"))
        }
        _ => None,
    }
}
