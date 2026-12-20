//! Recovery for over-full context windows and refused model requests.
//!
//! A provider can refuse a request without naming its limit, and a single
//! oversized payload can stay over the gate even after compaction runs. This
//! module owns the conservative window inference and the bounded emergency
//! fold retry those cases share.

use houyicoder_context::{SessionId, SessionLogEntry};

use crate::agent::model_window::{record_inferred_context_window, record_learned_context_window};
use crate::agent::{RunError, Runner};

// Retries spent folding oversized single payloads out of an over-full request
// before failing closed.
const MAX_OVERSIZED_FOLDS: u32 = 8;

// Fraction of the rejected request's conservative input tokens learned as the
// enforced window when the provider names no numeric limit, nine tenths,
// rounded down and never zero.
const LEARNED_OVERFLOW_RATIO: u64 = 9;
const LEARNED_OVERFLOW_SCALE: u64 = 10;

/// Infer a conservative context window from the request a provider refused
/// without naming a numeric limit. Returns None when the measured input is
/// zero, because no finite limit can be derived from it.
fn inferred_window(conservative_input_tokens: u32) -> Option<u32> {
    if conservative_input_tokens == 0 {
        return None;
    }
    Some(
        (u64::from(conservative_input_tokens) * LEARNED_OVERFLOW_RATIO / LEARNED_OVERFLOW_SCALE)
            .max(1)
            .min(u64::from(u32::MAX)) as u32,
    )
}

impl Runner {
    /// Learn a context window from a provider refusal. A named enforced limit
    /// is authoritative, and an unnamed one lowers the learned value to the
    /// conservative inference. When neither yields a finite window, surface
    /// the unactionable overflow so the user can pick a catalog override.
    /// Returns the learned limit, if any.
    pub(super) fn learn_overflow_window(
        &self,
        active_model: &str,
        conservative_input_tokens: u32,
        enforced_limit: Option<u32>,
    ) -> Option<u32> {
        let inferred_limit = inferred_window(conservative_input_tokens);
        if let Some(limit) = enforced_limit {
            record_learned_context_window(active_model, Some(limit));
        } else if let Some(limit) = inferred_limit {
            record_inferred_context_window(active_model, limit);
        }
        let learned_limit = enforced_limit.or(inferred_limit);
        if learned_limit.is_none() {
            self.emit_unactionable_overflow(active_model);
        }
        learned_limit
    }

    /// Fold the largest oversized payload after compaction made no progress.
    /// Returns true when a fold was written and the caller should rebuild.
    pub(super) async fn fold_oversized_retry(
        &self,
        session: SessionId,
        events: &[SessionLogEntry],
        model: &str,
        folds: &mut u32,
    ) -> Result<bool, RunError> {
        if *folds >= MAX_OVERSIZED_FOLDS {
            return Ok(false);
        }
        let count = self.fold_oversized_tail(session, events, model).await?;
        *folds += count as u32;
        Ok(count > 0)
    }
}
