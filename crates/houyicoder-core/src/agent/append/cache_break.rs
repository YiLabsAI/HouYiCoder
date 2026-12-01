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

use houyicoder_protocol::llm::Usage;

use super::Runner;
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

    /// Compare cache_read against the expected shared prefix min(prev_input,
    /// current_input) and return the attributed cause when a break occurred.
    pub(super) fn detect_cache_break(&self, usage: &Usage) -> Option<&'static str> {
        if !usage.provenance.input_reported || !usage.provenance.cache_read_reported {
            return None;
        }
        let current_input = usage.input_tokens as u64;
        let current_read = usage.cache_read_input_tokens as u64;
        let Ok(mut baseline) = self.cache_break_baseline.lock() else {
            return None;
        };
        let prev = *baseline;
        let cause = if prev.has_seen_hit
            && let Some(prev_input) = prev.prev_input
        {
            let expected = prev_input.min(current_input);
            let shortfall = expected.saturating_sub(current_read);
            let threshold = CACHE_BREAK_MIN_TOKENS.max(expected / CACHE_BREAK_PCT_DIVISOR);
            if shortfall > threshold {
                let attributed = self.cache_break_cause();
                if prev.prev_cache_read == Some(0)
                    && current_read == 0
                    && attributed == Some("unknown")
                {
                    None
                } else {
                    attributed
                }
            } else {
                None
            }
        } else {
            None
        };
        baseline.record(current_input, current_read);
        cause
    }

    /// Name what broke the cached prefix.
    ///
    /// Ordered from the most specific cause to the least: a boundary the user
    /// chose, a model switch, then a change in one half or section of the
    /// prefix, then the idle gap that let the provider's cache expire. Only
    /// when none of those applies is the cause genuinely unknown, and saying so
    /// is honest rather than a guess.
    pub(super) fn cache_break_cause(&self) -> Option<&'static str> {
        if self.cache_compact_flag.load(Ordering::Relaxed) {
            return Some("compact");
        }
        if self.cache_model_switch_flag.load(Ordering::Relaxed) {
            return Some("model-switch");
        }
        let previous = self.cache_prev_prefix.lock().ok().and_then(|slot| *slot);
        if let Some((previous, previous_at)) = previous {
            if let Some(current) = self.context_builder.prompt_hash() {
                if current.system != previous.system {
                    return Some(current.sections.diff_cause(previous.sections));
                }
                if current.tools != previous.tools {
                    return Some("tools-changed");
                }
            }
            // The system and tools halves are unchanged; a retention demotion
            // in this turn's assembly is the specific cause of the drop.
            if self.cached_prefix.retention_demoted() {
                return Some("retention-demoted");
            }
            // The prefix is identical, so the miss is the provider letting
            // its cache expire while the session sat idle.
            if now_millis().saturating_sub(previous_at) >= CACHE_TTL_MS {
                return Some("ttl-expired");
            }
            return Some("unknown");
        }
        if self.cached_prefix.retention_demoted() {
            return Some("retention-demoted");
        }
        // A reopened session has no prefix hash from this process yet, but it
        // restored the last completion's clock. An idle gap at or past the
        // declared TTL is the one cause that evidence can still name.
        let seeded = self.cached_prefix.last_completion_ts();
        if seeded > 0 && now_millis().saturating_sub(seeded) >= CACHE_TTL_MS {
            return Some("ttl-expired");
        }
        Some("unknown")
    }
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
