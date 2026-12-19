//! Why the cached prefix broke.
//!
//! The provider reports a cache miss through a drop in cache-read tokens; that
//! number says the prefix changed but not what changed. This module detects
//! shortfalls against the expected shared prefix min(previous input, current
//! input) and names the cause, from the most specific to the least, so a
//! reader chasing a cache regression knows which section of the prefix to look
//! at.

use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use houyicoder_context::{SessionEvent, SessionId};
use houyicoder_protocol::llm::Usage;

use super::Runner;
use crate::agent::RunError;
use crate::agent::context::cache_liveness::CACHE_TTL_MS;

/// Minimum missed tokens before a shortfall registers as a cache break,
/// filtering block-alignment noise on small requests.
const CACHE_BREAK_MIN_TOKENS: u64 = 4_096;

/// Expected-prefix divisor for the relative shortfall gate (10 percent).
const CACHE_BREAK_PCT_DIVISOR: u64 = 10;

/// Previous call's input and cache-read baseline for break detection.
///
/// Tracks whether the session has ever seen a cache hit since start or clear so
/// a non-caching provider or cold first call never emits spurious breaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CacheBreakBaseline {
    pub(crate) prev_input: Option<u64>,
    pub(crate) prev_cache_read: Option<u64>,
    pub(crate) has_seen_hit: bool,
}

impl CacheBreakBaseline {
    /// Fold one reported call into the baseline.
    pub(crate) fn record(&mut self, input: u64, cache_read: u64) {
        self.prev_input = Some(input);
        self.prev_cache_read = Some(cache_read);
        if cache_read > 0 {
            self.has_seen_hit = true;
        }
    }
}

impl Runner {
    /// Reset break-detection state at a ContextCleared boundary.
    pub(crate) fn reset_cache_break_baseline(&self) {
        if let Ok(mut baseline) = self.cache_break_baseline.lock() {
            *baseline = CacheBreakBaseline::default();
        }
        if let Ok(mut slot) = self.cache_prev_prefix.lock() {
            *slot = None;
        }
    }

    /// Detect a cache break, reset the turn flags, and append the durable
    /// CacheBreak event with the figures the detector already computed.
    pub(crate) async fn append_cache_break(
        &self,
        session: SessionId,
        usage: &Usage,
    ) -> Result<(), RunError> {
        let report = self.detect_cache_break(usage);
        self.cache_compact_flag.store(false, Ordering::Relaxed);
        self.cache_model_switch_flag.store(false, Ordering::Relaxed);
        if let Some(report) = report {
            self.store
                .append(super::new_event(
                    session,
                    SessionEvent::CacheBreak {
                        cause: report.cause.to_string(),
                        prev_input_tokens: Some(report.prev_input_tokens),
                        input_tokens: Some(report.input_tokens),
                        cache_read_tokens: Some(report.cache_read_tokens),
                        shortfall_tokens: Some(report.shortfall_tokens),
                        idle_ms: report.idle_ms,
                        folded_payloads: report.folded_payloads,
                    },
                ))
                .await?;
        }
        Ok(())
    }

    /// Compare cache_read against the expected shared prefix min(prev_input,
    /// current_input) and return the attributed cause and figures when a
    /// break occurred.
    fn detect_cache_break(&self, usage: &Usage) -> Option<CacheBreakReport> {
        let folded_payloads = self.cached_prefix.take_payload_folded_turn();
        if !usage.provenance.input_reported || !usage.provenance.cache_read_reported {
            return None;
        }
        let current_input = usage.input_tokens as u64;
        let current_read = usage.cache_read_input_tokens as u64;
        let Ok(mut baseline) = self.cache_break_baseline.lock() else {
            return None;
        };
        let prev = *baseline;
        let report = if prev.has_seen_hit
            && let Some(prev_input) = prev.prev_input
        {
            let expected = prev_input.min(current_input);
            let shortfall = expected.saturating_sub(current_read);
            let threshold = CACHE_BREAK_MIN_TOKENS.max(expected / CACHE_BREAK_PCT_DIVISOR);
            if shortfall > threshold {
                let attributed = self.cache_break_cause_with(folded_payloads > 0);
                let suppressed = matches!(attributed, Some(("unknown", _)))
                    && prev.prev_cache_read == Some(0)
                    && current_read == 0;
                if suppressed {
                    None
                } else {
                    attributed.map(|(cause, idle_ms)| CacheBreakReport {
                        cause,
                        prev_input_tokens: prev_input,
                        input_tokens: current_input,
                        cache_read_tokens: current_read,
                        shortfall_tokens: shortfall,
                        idle_ms,
                        folded_payloads: (folded_payloads > 0).then_some(folded_payloads),
                    })
                }
            } else {
                None
            }
        } else {
            None
        };
        baseline.record(current_input, current_read);
        report
    }

    fn cache_break_cause_with(&self, payload_folded: bool) -> Option<(&'static str, Option<u64>)> {
        if self.cache_compact_flag.load(Ordering::Relaxed) {
            return Some(("compact", None));
        }
        if self.cache_model_switch_flag.load(Ordering::Relaxed) {
            return Some(("model-switch", None));
        }
        let previous = self.cache_prev_prefix.lock().ok().and_then(|slot| *slot);
        if let Some((previous, previous_at)) = previous {
            if let Some(current) = self.context_builder.prompt_hash() {
                if current.system != previous.system {
                    return Some((current.sections.diff_cause(previous.sections), None));
                }
                if current.tools != previous.tools {
                    return Some(("tools-changed", None));
                }
            }
            // The system and tools halves are unchanged; a retention demotion
            // in this turn's assembly is the specific cause of the drop.
            if self.cached_prefix.retention_demoted() {
                return Some(("retention-demoted", None));
            }
            if self.cached_prefix.reasoning_stripped() {
                return Some(("turn-reasoning-strip", None));
            }
            // The prefix is identical, so the miss is the provider letting
            // its cache expire while the session sat idle.
            let idle = now_millis().saturating_sub(previous_at);
            if idle >= CACHE_TTL_MS {
                return Some(("ttl-expired", Some(idle)));
            }
            if payload_folded {
                return Some(("payload-fold", None));
            }
            return Some(("unknown", None));
        }
        if self.cached_prefix.retention_demoted() {
            return Some(("retention-demoted", None));
        }
        if self.cached_prefix.reasoning_stripped() {
            return Some(("turn-reasoning-strip", None));
        }
        // A reopened session has no prefix hash from this process yet, but it
        // restored the last completion's clock. An idle gap at or past the
        // declared TTL is the one cause that evidence can still name.
        let seeded = self.cached_prefix.last_completion_ts();
        if seeded > 0 {
            let idle = now_millis().saturating_sub(seeded);
            if idle >= CACHE_TTL_MS {
                return Some(("ttl-expired", Some(idle)));
            }
        }
        if payload_folded {
            return Some(("payload-fold", None));
        }
        Some(("unknown", None))
    }
}

/// Figures captured for one detected cache break.
struct CacheBreakReport {
    cause: &'static str,
    prev_input_tokens: u64,
    input_tokens: u64,
    cache_read_tokens: u64,
    shortfall_tokens: u64,
    idle_ms: Option<u64>,
    folded_payloads: Option<u32>,
}

/// The wall clock in milliseconds, for the idle-gap comparison.
pub(super) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
