//! Plan a fold batch for inline payloads and record it before the request.
//!
//! The assembly serves the folded form once the decision is held, and a resumed
//! process restores the same decisions from the log, so the request bytes
//! stay identical across processes while the cache is live.

use houyicoder_context::{
    CachedBlockDecision, ContextSnapshot, SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_protocol::block_ref::block_addresses;
use houyicoder_protocol::frontend::context::force_compact_threshold;

use super::Runner;
use crate::agent::RunError;
use crate::agent::apply_manifest;
use crate::agent::context::fold::{
    FOLD_LABEL, FOLD_PROTECTED_TURNS, FOLD_SUPERSEDED_TURNS, PayloadKind, folded_args,
    folded_result, folded_user_input,
};
use crate::agent::context::retention::RetentionIndex;

/// Context pressure that lets a fold batch run while the cache is live.
const FOLD_PRESSURE_INPUT_TOKENS: u64 = 90_000;

/// Minimum tokens a live-cache batch must reclaim. Rewriting a payload near
/// the front of the request invalidates every cached token after it, so a
/// small reclaim costs far more cache than it saves; the batch waits for the
/// next open window or for a reclaim large enough to pay for the suffix.
const FOLD_PRESSURE_RECLAIM_TOKENS: u64 = 80_000;

/// Divisor of the observed input a live-cache batch must reclaim: the
/// invalidated suffix grows with the request, so the floor grows with it.
const FOLD_PRESSURE_RECLAIM_DIVISOR: u64 = 2;

/// Bytes per estimated token for the reclaim figure: a byte count is an
/// upper bound on the tokens the same text costs.
const BYTES_PER_TOKEN: u64 = 4;

/// Tokens a live-cache fold batch must reclaim at the given observed input.
fn live_reclaim_floor(observed: u64) -> u64 {
    FOLD_PRESSURE_RECLAIM_TOKENS.max(observed / FOLD_PRESSURE_RECLAIM_DIVISOR)
}

/// A single inline payload at least this large may be folded to recover from
/// an overflow that compaction cannot shrink. Smaller items are left for the
/// ordinary age-driven planner.
const FOLD_OVERSIZED_MIN_BYTES: u64 = 32_768;

/// One payload a batch would fold: its decision key and net saved bytes.
struct FoldPayload {
    key: String,
    saved_bytes: u64,
}

impl Runner {
    /// The events this turn's request and its fold plan both read: the
    /// manifest's selection, computed once. A compaction folds old events
    /// out of the request but leaves them in the log, so a plan that walked
    /// the log directly would count them as reclaimable every turn.
    pub(crate) async fn prepare_turn_events(
        &self,
        session: SessionId,
        snapshot: &ContextSnapshot,
        model: &str,
    ) -> Result<Vec<SessionLogEntry>, RunError> {
        let selected = match snapshot.manifest.as_ref() {
            Some(manifest) => {
                apply_manifest(&snapshot.events, manifest, Some(self.store.backend()))
            }
            None => snapshot.events.clone(),
        };
        self.plan_payload_folds(session, &selected, model).await?;
        Ok(selected)
    }

    /// Fold every eligible inline payload when a fold window is due, persist
    /// the decisions, and leave the next assembly to serve the folded forms.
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
        if events.is_empty() || !self.cached_prefix.folding_enabled() {
            return Ok(());
        }
        let index = RetentionIndex::new(events);
        let payloads = self.fold_candidates(events, &index);
        if !self.fold_batch_due(&payloads) {
            return Ok(());
        }
        for payload in &payloads {
            self.cached_prefix.hold_payload_fold(&payload.key);
        }
        // The folds ride their own record, additively restored: the block
        // map a later turn writes states block tiers only.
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
        // The request just shrank locally; the last provider-observed input
        // must no longer floor the next estimate, or the fold's own saving
        // would trigger a lossy compaction in the same turn.
        if let Ok(mut ol) = self.observability.lock() {
            ol.clear_last_turn_delta();
        }
        Ok(())
    }

    /// Fold the largest oversized, unfolded inline payload in the verbatim
    /// request to recover from an overflow compaction cannot shrink. Writes
    /// the decision to the log before the request is rebuilt so a resumed turn
    /// serves the same compact prefix. Returns the number of payloads folded.
    pub(crate) async fn fold_oversized_tail(
        &self,
        session: SessionId,
        events: &[SessionLogEntry],
        model: &str,
    ) -> Result<usize, RunError> {
        if !self.cached_prefix.folding_enabled() {
            return Ok(0);
        }
        let Some(key) = self.largest_oversized_payload(events) else {
            return Ok(0);
        };
        let mut folds = self.cached_prefix.payload_fold_snapshot();
        if !folds.iter().any(|row| row.block_ref == key) {
            folds.push(CachedBlockDecision {
                block_ref: key.clone(),
                decision: FOLD_LABEL.to_string(),
            });
            folds.sort_by(|a, b| a.block_ref.cmp(&b.block_ref));
        }
        self.store
            .append(super::new_event(
                session,
                SessionEvent::PayloadFolds {
                    folds,
                    model: model.to_string(),
                },
            ))
            .await?;
        self.cached_prefix.hold_payload_fold(&key);
        if let Ok(mut ol) = self.observability.lock() {
            ol.clear_last_turn_delta();
        }
        Ok(1)
    }

    /// The largest inline payload in the verbatim request that is not yet
    /// folded, would actually shrink, and is large enough to be worth folding
    /// to escape an overflow.
    fn largest_oversized_payload(&self, events: &[SessionLogEntry]) -> Option<String> {
        let index = RetentionIndex::new(events);
        let mut best: Option<(u64, String)> = None;
        for (position, entry) in events.iter().enumerate() {
            let (key, bytes, folded_bytes) = match &entry.event {
                SessionEvent::UserInput { text } => {
                    let event_id = entry.id.to_string();
                    let key = PayloadKind::UserInput.key(&event_id);
                    let bytes = text.len() as u64;
                    let folded = folded_user_input(&event_id, bytes, text);
                    (key, bytes, folded.len() as u64)
                }
                SessionEvent::ToolResult {
                    call_id, output, ..
                } if block_addresses(output).is_empty() => {
                    let key = PayloadKind::Result.key(call_id);
                    let tool = index
                        .call(call_id.as_str(), position)
                        .map(|(tool, _)| tool)
                        .unwrap_or("");
                    let bytes = serialized_len(output);
                    let folded = folded_result(tool, call_id, bytes, output);
                    (key, bytes, serialized_len(&folded))
                }
                SessionEvent::ToolCall { call_id, input, .. } => {
                    let key = PayloadKind::Arguments.key(call_id);
                    let event_id = entry.id.to_string();
                    let bytes = serialized_len(input);
                    let folded = folded_args(&event_id, bytes, input);
                    (key, bytes, serialized_len(&folded))
                }
                _ => continue,
            };
            if bytes < FOLD_OVERSIZED_MIN_BYTES
                || folded_bytes >= bytes
                || self.cached_prefix.payload_folded(&key)
            {
                continue;
            }
            if best.as_ref().is_none_or(|(largest, _)| bytes > *largest) {
                best = Some((bytes, key));
            }
        }
        best.map(|(_, key)| key)
    }

    /// The payloads still eligible and not yet folded, in one index pass.
    fn fold_candidates(
        &self,
        events: &[SessionLogEntry],
        index: &RetentionIndex<'_>,
    ) -> Vec<FoldPayload> {
        let mut payloads = Vec::new();
        for (i, entry) in events.iter().enumerate() {
            let (kind, call_id, tool, payload) = match &entry.event {
                SessionEvent::ToolResult {
                    call_id, output, ..
                } if block_addresses(output).is_empty() => (
                    PayloadKind::Result,
                    call_id.as_str(),
                    index
                        .call(call_id.as_str(), i)
                        .map(|(tool, _)| tool)
                        .unwrap_or(""),
                    output as &serde_json::Value,
                ),
                SessionEvent::ToolCall {
                    call_id,
                    tool,
                    input,
                } => (
                    PayloadKind::Arguments,
                    call_id.as_str(),
                    tool.as_str(),
                    input as &serde_json::Value,
                ),
                _ => continue,
            };
            // Cheap gates first: age and folded status cost no allocation.
            // Most events are too young or already folded, so this skips the
            // serialization for them entirely.
            let age = index.assistant_after(i);
            let old_enough = age >= FOLD_PROTECTED_TURNS;
            let stale = index.is_superseded(i) && age >= FOLD_SUPERSEDED_TURNS;
            if !(old_enough || stale) {
                continue;
            }
            if matches!(kind, PayloadKind::Arguments)
                && !matches!(tool, "write" | "edit" | "multiedit")
            {
                continue;
            }
            let key = kind.key(call_id);
            if self.cached_prefix.payload_folded(&key) {
                continue;
            }
            // Only now allocate: measure the payload and build the folded
            // form, so the cost falls on candidates alone.
            let bytes = serialized_len(payload);
            if bytes < kind.min_bytes() {
                continue;
            }
            let folded = if kind == PayloadKind::Arguments {
                folded_args(&entry.id.to_string(), bytes, payload)
            } else {
                folded_result(tool, call_id, bytes, payload)
            };
            let folded_bytes = serialized_len(&folded);
            if folded_bytes >= bytes {
                continue;
            }
            payloads.push(FoldPayload {
                key,
                saved_bytes: bytes - folded_bytes,
            });
        }
        payloads
    }

    /// Whether to commit this batch: an unconditional window (a reported
    /// cache collapse or a replaced transcript) takes what is left, while a
    /// live cache pays for the rewrite only when the unfolded leftovers are
    /// worth more than the floor. Local idle time opens no window: a server
    /// cache can stay warm for hours, and the provider's next report says
    /// whether the prefix is still live.
    fn fold_batch_due(&self, payloads: &[FoldPayload]) -> bool {
        let pending = self.cached_prefix.take_fold_pending();
        if payloads.is_empty() {
            return false;
        }
        let window_open = pending || !self.cached_prefix.cache_live();
        if window_open {
            return true;
        }
        let (observed, window) = self
            .observability
            .lock()
            .ok()
            .map(|ol| {
                (
                    ol.last_turn_delta().map(|delta| delta.input).unwrap_or(0),
                    ol.context_window(),
                )
            })
            .unwrap_or((0, 0));
        if observed <= FOLD_PRESSURE_INPUT_TOKENS {
            return false;
        }
        let window = if window > 0 {
            window
        } else {
            self.snapshot_inference().context_window
        };
        if window > 0
            && observed >= u64::from(force_compact_threshold(window)).saturating_mul(3) / 4
        {
            return false;
        }
        let savings: u64 = payloads
            .iter()
            .map(|payload| payload.saved_bytes)
            .fold(0, u64::saturating_add);
        savings / BYTES_PER_TOKEN >= live_reclaim_floor(observed)
    }
}

/// The serialized size of a payload, or zero when it cannot be serialized.
fn serialized_len(value: &serde_json::Value) -> u64 {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
