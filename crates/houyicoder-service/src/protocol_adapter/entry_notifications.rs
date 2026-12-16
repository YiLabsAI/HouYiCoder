//! Per-sequence notification mapping for durable session log entries: the
//! stateful pass that restores a turn's reasoning total and finish time on
//! records written before those figures existed.

use super::map_acpx_notification;
use houyicoder_context::{SessionEvent, SessionLogEntry};
use houyicoder_protocol::acpx::{AcpxMethod::ContextRunCompleted, AcpxNotification};

/// The completion notification carrying a turn's measured figures.
pub(super) fn run_completed_notification(
    ms: Option<u64>,
    reasoning_ms: Option<u64>,
    completed_at_ms: Option<u64>,
) -> AcpxNotification {
    AcpxNotification::new(
        ContextRunCompleted,
        serde_json::json!({
            "ms": ms,
            "reasoningMs": reasoning_ms,
            "completedAtMs": completed_at_ms,
        }),
    )
}

/// Maps a sequence of durable log entries to acpx notifications while
/// restoring the figures older records left off the turn-completion entry.
///
/// A turn that ended in an older log carries neither its reasoning total nor
/// its finish time on the completion entry, but the reasoning time is already
/// on disk as the sum of the turn's step timings, and the entry envelope
/// timestamp is the finish time. The mapper keeps the pending sum within the
/// current turn, clears it at a user input that opens the next turn, and
/// leaves a mid-turn input alone so steering does not erase the earlier
/// steps' reasoning time.
///
/// A step sum is only trusted once a turn boundary has been seen, so a walk
/// that starts in the middle of a turn never reports a partial sum as the
/// turn's reasoning total. The finish time is only derived when the reasoning
/// total was restored too: a record with neither figure on disk keeps its
/// old shape, which the reader already labels as a pure answer rather than a
/// measured turn that streamed no reasoning.
#[derive(Debug, Default)]
pub struct EntryNotificationMapper {
    pending_reasoning_ms: Option<u64>,
    saw_turn_boundary: bool,
}

impl EntryNotificationMapper {
    /// Forget the pending turn, for a log reset that starts a new epoch.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Map one durable entry, returning at most one acpx notification.
    pub fn map_entry(&mut self, entry: &SessionLogEntry) -> Option<AcpxNotification> {
        match &entry.event {
            SessionEvent::UserInput { .. } => {
                self.pending_reasoning_ms = None;
                self.saw_turn_boundary = true;
                map_acpx_notification(&entry.event)
            }
            SessionEvent::ModelStepTiming {
                reasoning_ms: Some(ms),
                ..
            } => {
                if self.saw_turn_boundary {
                    let sum = self.pending_reasoning_ms.unwrap_or(0).saturating_add(*ms);
                    self.pending_reasoning_ms = Some(sum);
                }
                None
            }
            SessionEvent::RunCompleted {
                ms,
                reasoning_ms,
                completed_at_ms,
                ..
            } => {
                let step_sum = self.pending_reasoning_ms.take();
                self.saw_turn_boundary = true;
                let resolved_reasoning = (*reasoning_ms).or(step_sum);
                let resolved_completed_at = (*completed_at_ms)
                    .or_else(|| (entry.ts > 0 && resolved_reasoning.is_some()).then_some(entry.ts));
                Some(run_completed_notification(
                    *ms,
                    resolved_reasoning,
                    resolved_completed_at,
                ))
            }
            _ => map_acpx_notification(&entry.event),
        }
    }
}
