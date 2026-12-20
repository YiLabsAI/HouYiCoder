//! Overflow recovery demotion of materialized block decisions.
//!
//! A request whose verbatim tail holds only stored blocks cannot shrink through
//! inline folding. Lowering every held materialize decision to the preview tier
//! rebuilds the prefix once and keeps later assemblies lowered until a clear or
//! a rewriting compaction replaces the transcript.

use super::CachedPrefixState;
use crate::agent::context::retention::RetentionDecision;

impl CachedPrefixState {
    /// Lower every held materialized block to a summary and keep later
    /// materialize tiers lowered for this generation. Returns true when the
    /// caller has stored blocks to demote and the demotion was not active, so
    /// overflow recovery rebuilds once.
    pub(crate) fn demote_materialized_decisions(&self, has_stored_blocks: bool) -> bool {
        if !has_stored_blocks {
            return false;
        }
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.materialize_demoted {
            return false;
        }
        let mut changed = false;
        for held in state.decisions.values_mut() {
            if held.decision == RetentionDecision::Materialize {
                held.decision = RetentionDecision::Summarize;
                changed = true;
            }
        }
        state.materialize_demoted = true;
        if changed {
            state.dirty = true;
        }
        state.prefix_changed = true;
        state.retention_demoted = true;
        state.fold_intent_pending = true;
        true
    }

    /// Whether overflow recovery lowered materialized blocks for this
    /// generation.
    pub(crate) fn materialize_demoted(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.materialize_demoted)
            .unwrap_or(false)
    }
}
