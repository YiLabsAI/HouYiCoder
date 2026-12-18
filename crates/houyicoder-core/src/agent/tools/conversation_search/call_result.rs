//! Reading one tool call's recorded result verbatim.
//!
//! A folded result reaches the request as a compact stub, but the log keeps
//! the whole answer. This read walks the durable log the same way the
//! keyword search does and serves the result paged by characters, so the
//! model can always read what it was given.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use houyicoder_api::session::{SessionLog, TrajectoryPosition};
use houyicoder_context::{ContextRecallMode, EventId, SessionEvent, SessionId};
use houyicoder_protocol::extension::ToolError;
use serde_json::{Value, json};

use super::{ConversationSearchTool, TRANSCRIPT_PAGE, folded_event_ids, record_context_recall};
use crate::agent::context::fold::PayloadKind;

/// The most characters one call result read returns.
pub(super) const MAX_READ_CHARS: usize = 8_000;

impl ConversationSearchTool {
    /// Serve one call's recorded result verbatim, paged by characters.
    pub(super) async fn read_call_result(
        &self,
        session: SessionId,
        call_id: &str,
        offset: Option<usize>,
        len: Option<usize>,
    ) -> Result<Value, ToolError> {
        let found = find_call_result(&self.store, session, call_id)?;
        let Some((event_id, text, inline_folded)) = found else {
            let message = format!("no tool result recorded for call_id {call_id}");
            record_context_recall(
                &*self.store,
                session,
                ContextRecallMode::Stored,
                None,
                message.len(),
            )
            .await;
            return Ok(json!({ "result": message }));
        };
        let compacted = folded_event_ids(&self.store, session)
            .await
            .contains(&event_id);
        if inline_folded || compacted {
            self.recall_meter.fetch_add(1, Ordering::Relaxed);
        }
        let total = text.chars().count();
        let start = offset.unwrap_or(0).min(total);
        let take = len.unwrap_or(MAX_READ_CHARS).min(MAX_READ_CHARS);
        let end = start.saturating_add(take).min(total);
        let page: String = text.chars().skip(start).take(end - start).collect();
        let matches = u32::from(inline_folded || compacted);
        record_context_recall(
            &*self.store,
            session,
            ContextRecallMode::Stored,
            Some(matches),
            page.len(),
        )
        .await;
        Ok(json!({
            "result": {
                "call_id": call_id,
                "offset": start,
                "total": total,
                "text": page,
            }
        }))
    }
}

/// Walk the log for the result a call id names: its event id, the exact
/// text the transcript renders for it, and whether a fold batch replaced it
/// in the live request.
fn find_call_result(
    store: &Arc<dyn SessionLog>,
    session: SessionId,
    call_id: &str,
) -> Result<Option<(EventId, String, bool)>, ToolError> {
    let key = PayloadKind::Result.key(call_id);
    let mut found: Option<(EventId, String)> = None;
    let mut inline_folded = false;
    let mut position = TrajectoryPosition::start();
    loop {
        let page = store
            .trajectory_page(session, position, TRANSCRIPT_PAGE)
            .map_err(|e| ToolError::Failed(format!("conversation_search: read: {e}")))?;
        let moved = page.next != position;
        position = page.next;
        for event in &page.events {
            match &event.event {
                SessionEvent::ToolResult {
                    call_id: id,
                    output,
                    ..
                } if id == call_id => found = Some((event.id, output.to_string())),
                SessionEvent::PayloadFolds { folds, .. }
                    if folds.iter().any(|row| row.block_ref == key) =>
                {
                    inline_folded = true;
                }
                _ => {}
            }
        }
        if !moved {
            break;
        }
    }
    Ok(found.map(|(id, text)| (id, text, inline_folded)))
}
