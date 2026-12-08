//! Plan a fold batch for inline payloads and record it before the request.
//!
//! The assembly serves the stub once the decision is held, and a resumed
//! process restores the same decisions from the log, so the request bytes
//! stay identical across processes while the cache is live.

use houyicoder_context::{SessionEvent, SessionId, SessionLogEntry};
use houyicoder_protocol::block_ref::block_addresses;

use super::Runner;
use super::cache_break::now_millis;
use crate::agent::RunError;
use crate::agent::context::cache_liveness::CACHE_TTL_MS;
use crate::agent::context::fold::{FOLD_STUB_EDGE_BYTES, PayloadKind, eligible};
use crate::agent::context::retention::RetentionIndex;

/// Context pressure that lets a fold batch run while the cache is live.
const FOLD_PRESSURE_INPUT_TOKENS: u64 = 90_000;

/// Tokens a pressure-triggered batch must reclaim to pay for its rewrite.
const FOLD_PRESSURE_RECLAIM_TOKENS: u64 = 25_000;

/// Bytes per estimated token for the reclaim figure: a byte count is an
/// upper bound on the tokens the same text costs.
const BYTES_PER_TOKEN: u64 = 4;

impl Runner {
    /// Fold every eligible inline payload when a fold window is due, persist
    /// the decisions, and leave the next assembly to serve the stubs.
    ///
    /// Called before the request is built: the decision record must be on the
    /// log before the provider sees the folded bytes, so a crash between the
    /// two cannot resume into a different prefix.
    pub(crate) async fn plan_payload_folds(
        &self,
        session: SessionId,
        events: &[SessionLogEntry],
        model: &str,
    ) -> Result<(), RunError> {
        if events.is_empty() || !self.fold_window_due(events) {
            return Ok(());
        }
        let index = RetentionIndex::new(events);
        let mut recorded = 0usize;
        for (i, entry) in events.iter().enumerate() {
            let (kind, call_id, tool, bytes) = match &entry.event {
                SessionEvent::ToolResult {
                    call_id, output, ..
                } => {
                    // A block_ref result is a pointer the tier policy already
                    // bounds; folding it again would hide where it points.
                    if !block_addresses(output).is_empty() {
                        continue;
                    }
                    (
                        PayloadKind::Result,
                        call_id.as_str(),
                        index.call_tool(call_id.as_str(), i).unwrap_or(""),
                        serialized_len(output),
                    )
                }
                SessionEvent::ToolCall {
                    call_id,
                    tool,
                    input,
                } => (
                    PayloadKind::Arguments,
                    call_id.as_str(),
                    tool.as_str(),
                    serialized_len(input),
                ),
                _ => continue,
            };
            let age = index.assistant_after(i);
            let superseded = index.is_superseded(i);
            if !eligible(kind, tool, bytes, age, superseded) {
                continue;
            }
            if self.cached_prefix.payload_folded(&kind.key(call_id)) {
                continue;
            }
            self.cached_prefix
                .hold_payload_fold(&kind.key(call_id), bytes, age);
            recorded += 1;
        }
        if recorded > 0 {
            // The folds ride their own record, additively restored: the
            // block map a later turn writes states block tiers only and
            // must not erase them.
            let folds = self.cached_prefix.payload_fold_snapshot();
            self.store
                .append(super::new_event(
                    session,
                    SessionEvent::PayloadFolds {
                        folds,
                        model: model.to_string(),
                    },
                ))
                .await?;
        }
        Ok(())
    }

    /// Whether a fold batch may run now: the cache collapsed, the transcript
    /// was replaced, the cache lifetime lapsed, or the request is large
    /// enough that the reclaimed payloads pay for the one rewrite.
    fn fold_window_due(&self, events: &[SessionLogEntry]) -> bool {
        if self.cached_prefix.take_fold_pending() {
            return true;
        }
        if !self.cached_prefix.cache_live() {
            return true;
        }
        let idle = now_millis().saturating_sub(self.cached_prefix.last_completion_ts());
        if idle >= CACHE_TTL_MS {
            return true;
        }
        let observed = self
            .observability
            .lock()
            .ok()
            .and_then(|ol| ol.last_turn_delta().map(|delta| delta.input))
            .unwrap_or(0);
        observed > FOLD_PRESSURE_INPUT_TOKENS
            && reclaimable_tokens(events) >= FOLD_PRESSURE_RECLAIM_TOKENS
    }
}

/// The tokens an eligible fold would reclaim, estimated from payload bytes.
fn reclaimable_tokens(events: &[SessionLogEntry]) -> u64 {
    let index = RetentionIndex::new(events);
    let mut bytes: u64 = 0;
    for (i, entry) in events.iter().enumerate() {
        let (kind, tool, size) = match &entry.event {
            SessionEvent::ToolResult {
                call_id, output, ..
            } if block_addresses(output).is_empty() => (
                PayloadKind::Result,
                index.call_tool(call_id.as_str(), i).unwrap_or(""),
                serialized_len(output),
            ),
            SessionEvent::ToolCall { tool, input, .. } => {
                (PayloadKind::Arguments, tool.as_str(), serialized_len(input))
            }
            _ => continue,
        };
        let age = index.assistant_after(i);
        if eligible(kind, tool, size, age, index.is_superseded(i)) {
            // The stub keeps the payload's edges, so the net reduction is
            // below the payload size.
            bytes = bytes.saturating_add(size.saturating_sub(FOLD_STUB_EDGE_BYTES));
        }
    }
    bytes / BYTES_PER_TOKEN
}

/// The serialized size of a payload, or zero when it cannot be serialized.
fn serialized_len(value: &serde_json::Value) -> u64 {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
