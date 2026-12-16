//! The outbound session/update stream: durable turn records and the run's
//! live events (response deltas, paced tool progress, user notices), each
//! wrapped in the session notification envelope and sent in the order the
//! run produced it.

use std::future::pending;
use std::sync::atomic::Ordering;
use std::time::Instant;

use super::AcpServer;
use crate::acp::transport::SessionTransport;
use crate::protocol_adapter::{
    map_notice, map_session_update, map_stream_event, map_tool_progress, tool_title,
};
use crate::turn_events::{TurnEventSubscriber, TurnStreamEvent};
use houyicoder_api::agent_event::{ResponseStreamEvent, ToolExecutionEvent, UserNoticeEvent};
use houyicoder_api::session::{TrajectoryPages, TrajectoryPosition};
use houyicoder_context::{SessionEvent, SessionId, SessionLogEntry};
use houyicoder_protocol::acp_wire::AcpNotification;
use houyicoder_protocol::acpx::AcpxMethod;
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::framing::encode;
use houyicoder_protocol::frontend::ContentBlock;
use houyicoder_protocol::frontend::session_update::{
    ContentChunk, Plan, PlanEntry, PlanEntryPriority, PlanEntryStatus, SessionUpdate,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, UsageUpdate,
};
use houyicoder_protocol::todo::{TodoListResult, TodoStatus, is_todo_result};

/// A session/update notification in the envelope the base protocol defines:
/// the session it belongs to, and the update nested under its own key. A
/// client that reads the envelope drops an update sent without it.
pub(super) fn session_notification(
    session: SessionId,
    update: &SessionUpdate,
) -> Result<AcpNotification, ProtocolError> {
    let params = serde_json::json!({
        "sessionId": session.to_string(),
        "update": serde_json::to_value(update).map_err(|e| {
            ProtocolError::new(ErrorCategory::InvalidFrame, e.to_string(), false)
        })?,
    });
    Ok(AcpNotification::new("session/update", params))
}

/// Build a Plan update from a todo_write result. The committed checklist is
/// preferred; a result from an older host carries only the legacy todos list.
/// Each entry maps to a neutral-priority plan entry. A legacy cleared result
/// maps to an empty plan so the client clears its panel; a result without
/// either list, an error payload, or a call that was not todo_write yields
/// None.
pub(super) fn plan_from_todo_output(
    output: &serde_json::Value,
    is_todo_call: bool,
) -> Option<Plan> {
    if !is_todo_call || !is_todo_result(output) {
        return None;
    }
    let result: TodoListResult = serde_json::from_value(output.clone()).ok()?;
    let entries = match result.committed_entries() {
        Some(entries) => entries
            .iter()
            .map(|entry| PlanEntry {
                content: entry.content.clone(),
                priority: PlanEntryPriority::Medium,
                status: match entry.status {
                    TodoStatus::InProgress => PlanEntryStatus::InProgress,
                    TodoStatus::Completed => PlanEntryStatus::Completed,
                    TodoStatus::Pending => PlanEntryStatus::Pending,
                },
                meta: None,
            })
            .collect(),
        None if result.cleared => Vec::new(),
        None => return None,
    };
    Some(Plan {
        entries,
        meta: None,
    })
}

/// The next live event, or pending forever when no stream is installed. A
/// select branch that never resolves keeps the run future and the frame
/// reader as the only live branches, so the absence of a stream costs
/// nothing. A stream whose producer is gone is dropped here rather than
/// polling a closed receiver on every turn of the loop.
pub(super) async fn next_turn_event(events: &mut Option<TurnEventSubscriber>) -> TurnStreamEvent {
    if let Some(stream) = events.as_mut()
        && let Some(event) = stream.recv().await
    {
        return event;
    }
    *events = None;
    pending().await
}

impl AcpServer {
    /// Read every durable event appended since the last drain, advancing the
    /// pushed cursor past them. An absolute ordinal of history means drops cannot
    /// re-send records the client already saw as soon as the window moved. A
    /// read that fails leaves the position after the records it did report, so
    /// the next pass resumes there instead of repeating them.
    pub(super) fn drain_pushed(&mut self) -> Vec<SessionLogEntry> {
        let store = self.runner.store();
        let pages = TrajectoryPages::new(store.as_ref(), self.session, self.pushed_through);
        let mut events = Vec::new();
        for page in pages {
            match page {
                Ok(page) => {
                    self.pushed_through = page.next;
                    events.extend(page.events);
                }
                Err(e) => {
                    tracing::warn!("durable read for session {} stopped: {e}", self.session);
                    break;
                }
            }
        }
        events
    }

    /// Push every durable turn event the client has not seen yet, in the order
    /// the engine appended them.
    pub(super) async fn push_pending(
        &mut self,
        io: &mut SessionTransport,
    ) -> Result<(), ProtocolError> {
        let events = self.drain_pushed();
        for ev in &events {
            self.push_durable_event(io, ev).await?;
        }
        Ok(())
    }

    /// Replay the whole durable history of this session to a client that just
    /// reattached. Each page is read from the durable log and its records are
    /// mapped the way the live push maps a durable record: UserInput is sent
    /// (the reattaching client has none), a ToolCall carries its title, and
    /// text is never suppressed by streamed_text because nothing streamed it
    /// this connection. The pushed cursor advances to the last page read, so
    /// the next push_pending resumes past the history rather than resending
    /// it. A record too wide to encode is replaced by a short notice so one
    /// oversized row does not abort the replay. A trailing ToolCall with no
    /// result (a turn cut off mid-call) is closed as failed so the client does
    /// not wait on a call that will never finish.
    pub(super) async fn replay_history(
        &mut self,
        io: &mut SessionTransport,
    ) -> Result<(), ProtocolError> {
        let mut open_calls: Vec<String> = Vec::new();
        let store = self.runner.store();
        let pages = TrajectoryPages::new(store.as_ref(), self.session, TrajectoryPosition::start());
        for page in pages {
            let page = match page {
                Ok(page) => page,
                Err(e) => {
                    tracing::warn!("history replay for session {} stopped: {e}", self.session);
                    break;
                }
            };
            for ev in &page.events {
                self.replay_record(io, ev, &mut open_calls).await?;
            }
            // Never move the cursor backward: a second load on the same
            // connection that stops mid-page must not rewind past records an
            // earlier pass already pushed.
            if page.next.index > self.pushed_through.index {
                self.pushed_through = page.next;
            }
        }
        self.fail_open_calls(io, &open_calls).await?;
        Ok(())
    }

    /// Map one durable record to its session/update and send it, tracking
    /// tool calls so a call with no result can be closed at the end. A frame
    /// too large to encode becomes a short agent notice instead of aborting
    /// the replay, since a later page may still hold records the client wants.
    async fn replay_record(
        &mut self,
        io: &mut SessionTransport,
        ev: &SessionLogEntry,
        open_calls: &mut Vec<String>,
    ) -> Result<(), ProtocolError> {
        if let SessionEvent::ToolCall { call_id, .. } = &ev.event {
            open_calls.push(call_id.clone());
        }
        if let SessionEvent::ToolResult { call_id, .. } = &ev.event
            && let Some(pos) = open_calls.iter().position(|id| id == call_id)
        {
            open_calls.remove(pos);
        }
        let Some(mut update) = map_session_update(&ev.event) else {
            return Ok(());
        };
        if let (SessionEvent::ToolCall { tool, input, .. }, SessionUpdate::ToolCall(call)) =
            (&ev.event, &mut update)
        {
            call.title = tool_title(tool, Some(input));
        }
        let notification = session_notification(self.session, &update)?;
        // A tool result's update carries the call's raw output, which can be
        // wider than one frame. That one record must still mark the call
        // complete, or its card spins forever, so it degrades to a completion
        // without the output rather than to a text notice.
        if let SessionEvent::ToolResult { call_id, .. } = &ev.event {
            return self.send_tool_completion(io, call_id, &notification).await;
        }
        self.send_or_placeholder(io, &notification).await
    }

    /// Send a tool result's completion update, dropping the raw output when
    /// the frame exceeds the per-message bound so the call still ends removed
    /// from progress rather than left open.
    async fn send_tool_completion(
        &self,
        io: &mut SessionTransport,
        call_id: &str,
        notification: &AcpNotification,
    ) -> Result<(), ProtocolError> {
        match encode(notification).map_err(ProtocolError::from) {
            Ok(frame) => io.send_frame(frame).await,
            Err(e) if e.category == ErrorCategory::MessageTooLarge => {
                let update = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    call_id.to_string(),
                    ToolCallUpdateFields::new().status(ToolCallStatus::Completed),
                ));
                let notification = session_notification(self.session, &update)?;
                self.send_typed(io, &notification).await
            }
            Err(e) => Err(e),
        }
    }

    /// Close every tool call still open at the end of replay as failed, so a
    /// client stops spinning on a call whose turn was cut off before its
    /// result was appended.
    async fn fail_open_calls(
        &mut self,
        io: &mut SessionTransport,
        open_calls: &[String],
    ) -> Result<(), ProtocolError> {
        for call_id in open_calls {
            let update = SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call_id.clone(),
                ToolCallUpdateFields::new().status(ToolCallStatus::Failed),
            ));
            let notification = session_notification(self.session, &update)?;
            self.send_or_placeholder(io, &notification).await?;
        }
        Ok(())
    }

    /// Send one notification, or a short agent notice when the frame exceeds
    /// the per-message bound. A record that cannot be encoded is one row the
    /// client does not get; replacing it with a notice keeps the rest of the
    /// replay flowing rather than failing the whole load on it.
    async fn send_or_placeholder(
        &self,
        io: &mut SessionTransport,
        notification: &AcpNotification,
    ) -> Result<(), ProtocolError> {
        match encode(notification).map_err(ProtocolError::from) {
            Ok(frame) => io.send_frame(frame).await,
            Err(e) if e.category == ErrorCategory::MessageTooLarge => {
                let notice =
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text {
                        text: "[a recorded message was too large to replay]".into(),
                    }));
                let notification = session_notification(self.session, &notice)?;
                self.send_typed(io, &notification).await
            }
            Err(e) => Err(e),
        }
    }

    /// Echo the prompt the client just sent as a user message chunk, so the
    /// host renders it before the answer rather than after it.
    pub(super) async fn echo_user_prompt(
        &self,
        io: &mut SessionTransport,
        text: &str,
    ) -> Result<(), ProtocolError> {
        let event = SessionEvent::UserInput {
            text: text.to_string(),
        };
        if let Some(update) = map_session_update(&event) {
            let notification = session_notification(self.session, &update)?;
            self.send_typed(io, &notification).await?;
        }
        Ok(())
    }

    /// Forward one engine turn event as a session/update notification.
    pub(super) async fn push_durable_event(
        &mut self,
        io: &mut SessionTransport,
        ev: &SessionLogEntry,
    ) -> Result<(), ProtocolError> {
        let notification = self.entry_notifications.map_entry(ev);
        if matches!(ev.event, SessionEvent::UserInput { .. }) {
            return Ok(());
        }
        if let SessionEvent::ToolCall { call_id, tool, .. } = &ev.event
            && tool == "todo_write"
        {
            self.todo_calls.insert(call_id.clone());
        }
        if let SessionEvent::ToolResult { call_id, .. } = &ev.event {
            self.completed_calls.insert(call_id.clone());
        }
        if self.suppresses_durable(&ev.event) {
            return Ok(());
        }
        if let Some(mut update) = map_session_update(&ev.event) {
            if let (SessionEvent::ToolCall { tool, input, .. }, SessionUpdate::ToolCall(call)) =
                (&ev.event, &mut update)
            {
                call.title = tool_title(tool, Some(input));
            }
            let notification = session_notification(self.session, &update)?;
            self.send_typed(io, &notification).await?;
        }
        if let SessionEvent::ToolResult {
            call_id, output, ..
        } = &ev.event
            && let Some(plan) = plan_from_todo_output(output, self.todo_calls.contains(call_id))
        {
            self.push_update(io, &SessionUpdate::Plan(plan)).await?;
        }
        // The audit events with no standard session/update variant travel on
        // the extension channel: the compaction boundary the client renders
        // as a CompactionUpdate, the summary, and the delivery marks. A
        // client that negotiated acpx gets them after the standard record.
        // One that did not is not sent a frame it cannot decode.
        if self.client_acpx
            && let Some(notification) = notification
        {
            self.send_typed(io, &notification).await?;
        }
        Ok(())
    }

    /// Whether a durable turn record repeats text the live stream already sent.
    pub(super) fn suppresses_durable(&self, event: &SessionEvent) -> bool {
        !self.stream_lossy
            && self.streamed_text.load(Ordering::Relaxed)
            && matches!(
                event,
                SessionEvent::AssistantMessage { .. } | SessionEvent::Reasoning { .. }
            )
    }

    /// Forward one live response delta as a session/update notification.
    pub(super) async fn push_delta(
        &self,
        io: &mut SessionTransport,
        delta: &ResponseStreamEvent,
    ) -> Result<(), ProtocolError> {
        if matches!(
            delta,
            ResponseStreamEvent::AssistantTextDelta { .. }
                | ResponseStreamEvent::ReasoningDelta { .. }
        ) {
            self.streamed_text.store(true, Ordering::Relaxed);
        }
        if let Some(update) = map_stream_event(delta) {
            let notification = session_notification(self.session, &update)?;
            self.send_typed(io, &notification).await?;
        }
        Ok(())
    }

    /// Send one session/update frame directly, for an update this turn built
    /// itself rather than mapped from a turn event, such as a child's status
    /// recorded on the parent call.
    pub(super) async fn push_update(
        &mut self,
        io: &mut SessionTransport,
        update: &SessionUpdate,
    ) -> Result<(), ProtocolError> {
        let notification = session_notification(self.session, update)?;
        self.send_typed(io, &notification).await
    }

    /// Send one session/update frame under another session's id, for a
    /// running child's own stream that the client renders as a child thread.
    /// An id that does not parse is not a child this server spawned, so the
    /// update is dropped rather than addressed to the wrong thread.
    pub(super) async fn push_update_to(
        &mut self,
        io: &mut SessionTransport,
        session: &str,
        update: &SessionUpdate,
    ) -> Result<(), ProtocolError> {
        let Some(target) = SessionId::from_display_string(session) else {
            // The bus may name a child this process cannot address (an
            // external child id); its durable log is still reachable.
            tracing::debug!(session, "child update names no local session");
            return Ok(());
        };
        let notification = session_notification(target, update)?;
        self.send_typed(io, &notification).await
    }

    /// Emit the context-watermark update after a turn so the client's usage
    /// meter shows the tokens this turn put in the request against the window.
    /// The used figure is the assembled-context occupancy, never the
    /// cumulative provider tally, so a long session never reads past 100%.
    pub(super) async fn emit_usage_update(
        &mut self,
        io: &mut SessionTransport,
    ) -> Result<(), ProtocolError> {
        let snapshot = self.runner.status_snapshot();
        let used = u64::from(snapshot.context_used_tokens.unwrap_or(0));
        let size = u64::from(snapshot.context_window);
        let update = SessionUpdate::UsageUpdate(UsageUpdate {
            used,
            size,
            meta: None,
        });
        self.push_update(io, &update).await
    }

    /// Forward one live turn event to the client. A tool update is preceded by
    /// the durable records it belongs to, so the call it updates has already
    /// been sent by the time the update arrives.
    pub(super) async fn push_stream_event(
        &mut self,
        io: &mut SessionTransport,
        event: &TurnStreamEvent,
    ) -> Result<(), ProtocolError> {
        match event {
            TurnStreamEvent::Response(delta) => {
                self.push_delta(io, delta).await?;
                self.push_pending(io).await?;
            }
            TurnStreamEvent::ToolProgress(progress) => {
                self.push_pending(io).await?;
                self.push_progress(io, progress).await?;
            }
            TurnStreamEvent::Notice(notice) => {
                self.push_pending(io).await?;
                self.push_notice(io, notice).await?;
            }
        }
        Ok(())
    }

    /// Record that this turn's live stream dropped events. The durable copy
    /// of the turn then stops being suppressed, so the text a lagging client
    /// missed still reaches it.
    pub(super) fn note_stream_lag(&mut self, events: &mut Option<TurnEventSubscriber>) {
        let lagged = events
            .as_mut()
            .map(TurnEventSubscriber::take_lagged)
            .unwrap_or(0);
        if lagged > 0 && !self.stream_lossy {
            self.stream_lossy = true;
            tracing::warn!(
                dropped = lagged,
                "live turn stream fell behind; the durable copy will be sent"
            );
        }
    }

    /// Send the events the model pushed in the run's final frame after the run
    /// future resolved. Without this the last deltas are lost when the durable
    /// Assistant message is suppressed by streamed_text.
    pub(super) async fn drain_event_tail(
        &mut self,
        io: &mut SessionTransport,
        events: &mut Option<TurnEventSubscriber>,
    ) -> Result<(), ProtocolError> {
        while let Some(event) = events.as_mut().and_then(TurnEventSubscriber::try_recv) {
            self.note_stream_lag(events);
            self.push_stream_event(io, &event).await?;
        }
        Ok(())
    }

    /// Forward one tool progress snapshot, at most once per interval per call.
    /// The throttle keeps a fast-reporting tool from filling the client
    /// stream; the call's completion update carries the final state, and a
    /// snapshot that arrives after it is dropped so a finished call never
    /// reads as still running.
    pub(super) async fn push_progress(
        &mut self,
        io: &mut SessionTransport,
        progress: &ToolExecutionEvent,
    ) -> Result<(), ProtocolError> {
        let ToolExecutionEvent::Progress { call_id, .. } = progress;
        if self.completed_calls.contains(call_id) {
            return Ok(());
        }
        if !self.progress.allow(call_id, Instant::now()) {
            return Ok(());
        }
        let notification = session_notification(self.session, &map_tool_progress(progress))?;
        self.send_typed(io, &notification).await
    }

    /// Forward one user-facing notice as agent text. The diagnostic log keeps
    /// the same text for a reader who was not connected.
    /// Forward one user-facing notice as a blockquoted agent message. A
    /// client that negotiated acpx receives a second copy on the extension
    /// channel so it can render the notice with system styling.
    pub(super) async fn push_notice(
        &self,
        io: &mut SessionTransport,
        notice: &UserNoticeEvent,
    ) -> Result<(), ProtocolError> {
        tracing::warn!("user notice: {}", notice.message);
        let notification = session_notification(self.session, &map_notice(notice))?;
        self.send_typed(io, &notification).await?;
        if self.client_acpx {
            let method = serde_json::to_value(&AcpxMethod::ContextUserNotice)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_default();
            let acpx = AcpNotification::new(method, serde_json::json!({ "text": &notice.message }));
            self.send_typed(io, &acpx).await?;
        }
        Ok(())
    }
}
