//! Session-log fold state for restoring cache liveness, break baselines,
//! and prompt epoch on reopen.

use std::sync::Mutex;

use houyicoder_context::{PromptFingerprintFields, SessionEvent, SessionLogEntry};

use crate::agent::append::cache_break::CacheBreakBaseline;
use crate::agent::context::cache_liveness::CachedPrefixState;
use crate::agent::context::prompt::cache::{PromptHash, SystemPromptHashes};

/// The running facts one log walk needs to restore the cache state.
#[derive(Default)]
pub(super) struct SeedState {
    pub(super) first_ts: Option<u64>,
    pub(super) epoch_ts: Option<u64>,
    pub(super) last_model: Option<String>,
    /// The prompt fingerprint the last call carried, so a reopened session
    /// can attribute the first break to an upgraded prompt or tool schema.
    pub(super) prev_prefix: Option<(PromptHash, u64)>,
}

impl SeedState {
    /// Fold one durable event into the seed state.
    pub(super) fn fold(
        &mut self,
        entry: &SessionLogEntry,
        cached: &CachedPrefixState,
        break_baseline: &Mutex<CacheBreakBaseline>,
    ) {
        self.first_ts.get_or_insert(entry.ts);
        match &entry.event {
            SessionEvent::ContextCleared { .. } => {
                cached.clear_decisions();
                self.prev_prefix = None;
                if let Ok(mut slot) = break_baseline.lock() {
                    *slot = CacheBreakBaseline::default();
                }
            }
            SessionEvent::CompactionBoundary { .. } => {
                cached.clear_decisions();
                self.prev_prefix = None;
            }
            // A compaction pass is not a turn call: it must not become the
            // cache baseline or break-detection predecessor a reopened
            // session seeds from the log.
            SessionEvent::TurnUsage {
                compaction: true, ..
            } => {}
            SessionEvent::TurnUsage {
                model,
                input_tokens,
                cache_read_input_tokens,
                input_reported,
                cache_read_reported,
                ..
            } => {
                if self
                    .last_model
                    .as_deref()
                    .is_some_and(|previous| previous != model)
                {
                    cached.clear_block_decisions();
                }
                self.last_model = Some(model.clone());
                cached.seed_turn(
                    entry.ts,
                    cache_read_reported.then_some(*cache_read_input_tokens),
                );
                if *input_reported
                    && *cache_read_reported
                    && let Ok(mut slot) = break_baseline.lock()
                {
                    slot.record(*input_tokens, *cache_read_input_tokens);
                }
            }
            SessionEvent::PayloadFolds { folds, .. } => cached.add_payload_folds(folds),
            SessionEvent::PromptFingerprint(PromptFingerprintFields {
                system,
                sections,
                tools,
            }) => {
                self.prev_prefix = Some((
                    PromptHash {
                        system: *system,
                        sections: SystemPromptHashes::from_array(*sections),
                        tools: *tools,
                    },
                    entry.ts,
                ));
            }
            SessionEvent::CacheDecisions { decisions, model } => {
                if model.is_empty() || self.last_model.as_deref() == Some(model.as_str()) {
                    cached.replace_decisions(decisions);
                } else {
                    cached.clear_block_decisions();
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish(self) -> Option<u64> {
        self.epoch_ts.or(self.first_ts)
    }
}
