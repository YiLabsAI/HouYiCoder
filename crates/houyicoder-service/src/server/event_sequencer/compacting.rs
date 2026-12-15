//! Compaction-span notification forwarding.
//!
//! A compaction span rides to the frontend as the ephemeral compacting
//! extension, so the spinner can show progress and clear the moment the span
//! ends. Split from the sequencer body to keep that body within its size
//! budget.

use houyicoder_api::agent_event::{CompactingEvent, EventHandler};
use houyicoder_protocol::acpx::{AcpxMethod, AcpxNotification};
use houyicoder_protocol::frontend::FrontendEvent;

use super::EventSequencer;

impl EventHandler<CompactingEvent> for EventSequencer {
    fn handle(&self, event: CompactingEvent) {
        // Ephemeral: a later frame supersedes it, and the end frame that turns
        // it off ships the same way, so a dropped one costs freshness, not the
        // ending. The run-finish also drops the frontend's run state.
        self.enqueue_ephemeral(FrontendEvent::Acpx {
            notification: AcpxNotification::new(
                AcpxMethod::Compacting,
                serde_json::json!({
                    "active": event.active,
                    "pre_tokens": event.pre_tokens,
                }),
            ),
        });
    }
}
