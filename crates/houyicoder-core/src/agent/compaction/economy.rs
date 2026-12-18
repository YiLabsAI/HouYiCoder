//! Economy-driven compaction decision: weigh projected cache savings against
//! rewrite + summarizer cost so compaction fires only when it saves money.
//! The ceiling-driven trigger (the absolute pre-flight buffer) always fires
//! regardless of cost — bricking is more expensive than any compact. The
//! economy gate runs BEFORE the ceiling to compact proactively when the
//! remaining turns make it worthwhile, and skips when a compact would cost
//! more than it saves (a short remaining horizon makes the rewrite a net
//! loss).
//!
//! The clear_at_least floor is DERIVED from the same rates, not a separate
//! magic constant: clear_at_least = rewrite_cost / (cache_read_saving ×
//! remaining_turns). This keeps the breakeven gate and the clear floor
//! consistent — a separate magic floor could disagree with the breakeven
//! (one passes, the other blocks), contradicting the decision.

use houyicoder_api::cost_model::ProviderCost;

use crate::agent::Runner;
use crate::agent::compaction::CompactionSuppression;
use crate::agent::compaction::shared_prefix;

/// The projected size of the assembled context AFTER a compaction (the
/// verbatim tail + the summary). The economy decision runs BEFORE the
/// compaction, so the caller estimates this. A rough estimate is fine —
/// the gate is conservative, and an over-estimate of new under-counts
/// savings (leans toward not compacting, which is safe).
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct CompactionEstimate {
    /// The current input-token count (pre-compact).
    pub old_tokens: u64,
    /// The projected input-token count after compaction.
    pub new_tokens: u64,
    /// The remaining turns in the run (for the savings horizon). A simple
    /// estimate (max_turns - current_turn) for now; an EWMA estimate lands
    /// when the proactive-lookahead wires.
    pub remaining_turns: u64,
    /// The summarizer's input-token cost (the LLM call to produce the summary
    /// re-bills the folded span).
    pub summarizer_input_tokens: u64,
    /// The summarizer's output-token cost (the summary text length).
    pub summarizer_output_tokens: u64,
    /// Whether the summary call reuses a live cached prefix, pricing the
    /// summarizer input at the cache-read rate instead of the input rate.
    pub shared_prefix_live: bool,
    /// Fixed token estimate of the instruction tail appended to the shared
    /// prefix, priced at the full input rate.
    pub instruction_tail_tokens: u64,
}

/// The economy decision: whether a compaction is economically worthwhile,
/// the cost breakdown, and the clear_at_least floor. The decision is
/// Economy (compact, it saves), Skip (not worth it, remaining horizon too
/// short or savings too thin), or Ceiling (the caller already decided via
/// the absolute buffer — this struct is not produced for that path).
#[derive(Debug, Clone, PartialEq)]
pub struct EconomyDecision {
    pub compact: bool,
    pub reason: EconomyReason,
    pub projected_savings: f64,
    pub rewrite_cost: f64,
    pub summarizer_cost: f64,
    /// The minimum tokens a compaction must clear to break even. DERIVED from
    /// the rates + remaining_turns, not a magic constant. A compaction that
    /// clears fewer than this is a net loss (the rewrite cost exceeds the
    /// per-turn savings over the remaining horizon).
    pub clear_at_least: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EconomyReason {
    /// Projected savings exceed rewrite + summarizer cost over the horizon.
    Economy,
    /// Savings do not cover the rewrite + summarizer cost (skip).
    BelowBreakeven,
    /// The clear_at_least floor was not met (a compaction would not clear
    /// enough to break even).
    BelowClearFloor,
    /// No remaining turns — a compact is always a loss (nothing left to save).
    NoHorizon,
    /// The compaction does not shrink the view (old == new) — nothing to save.
    NoShrink,
}

/// The longest future the economy estimate will price.
///
/// The savings side of the calculation counts a cache re-read per remaining
/// turn, so a horizon taken straight from the turn limit grows without bound:
/// raising the limit to support long tasks multiplied the projected saving by
/// the same factor and made every large view look worth compacting on its
/// first turn. Fifty turns is past the point where the answer stops changing
/// (the summarizer cost is paid once, so a longer horizon only scales the
/// saving it is compared against), and it keeps the estimate tied to a horizon
/// a reader would recognise rather than to a configuration number.
pub const ECONOMY_HORIZON_CAP: u64 = 50;

/// The context the economy threshold allows before a compaction is
/// considered, whatever the window.
pub const ECONOMY_COMPACT_TOKENS: u32 = 220_000;

/// The context past which a large-window session compacts regardless of the
/// economy estimate.
pub const FORCE_COMPACT_TOKENS: u32 = 320_000;

/// The verbatim tail a compaction leaves behind, in tokens. The tail keeps
/// the recent rounds; the rest of the request is the static prompt.
pub const POST_COMPACT_TAIL_TOKENS: u32 = 8_000;

/// The size at which the economy gate considers a compaction.
///
/// For a window of 440 thousand tokens or less this equals the force
/// threshold: half such a window is already past the cap, so crossing it
/// compacts without the estimate. The estimate only has a band on larger
/// windows, where the caps stay below half the window.
pub fn economy_threshold(window: u32) -> u32 {
    (window / 2).min(ECONOMY_COMPACT_TOKENS)
}

/// The size at which a large-window session compacts regardless of cost.
pub fn force_threshold(window: u32) -> u32 {
    (window / 2).min(FORCE_COMPACT_TOKENS)
}

/// Build a compaction estimate from the current input-token count, the
/// remaining turns, and the tokens the static prompt keeps. After compaction
/// the request holds the static prompt and the verbatim tail; the summarizer
/// re-bills the folded span at input plus a tenth at output. Rough but
/// conservative: an over-estimate of the new size under-counts savings,
/// leaning toward skipping.
///
/// The horizon is capped here rather than at the call site so every caller
/// prices the same future.
pub fn estimate_compaction(
    current_input_tokens: u32,
    remaining_turns: u64,
    static_overhead_tokens: u32,
) -> CompactionEstimate {
    let projected_new = static_overhead_tokens
        .saturating_add(POST_COMPACT_TAIL_TOKENS)
        .min(current_input_tokens);
    let folded = current_input_tokens.saturating_sub(projected_new);
    CompactionEstimate {
        old_tokens: current_input_tokens as u64,
        new_tokens: projected_new as u64,
        remaining_turns: remaining_turns.min(ECONOMY_HORIZON_CAP),
        summarizer_input_tokens: folded as u64,
        summarizer_output_tokens: (folded / 10) as u64,
        shared_prefix_live: false,
        instruction_tail_tokens: 0,
    }
}

/// Decide whether a compaction is economically worthwhile given the
/// estimate + the provider's cost rates. The decision uses:
/// - projected_savings = cache_read_rate × (old − new) × remaining_turns:
///   in a working session the prefix is re-read from the cache each turn,
///   so removing it saves the discounted read, not the base read. Pricing
///   the saving at the base rate overstated it by the cache discount.
/// - rewrite_cost = cache_write_rate × new (re-writing the compacted prefix
///   at the write premium).
/// - summarizer_cost = summarizer_input × input_rate + summarizer_output ×
///   output_rate (the LLM call to produce the summary).
/// - clear_at_least = rewrite_cost / (cache_read_rate × remaining_turns),
///   derived from the same rates so it cannot disagree with the breakeven.
///
/// The gate is conservative: any under-estimate of savings (a high new, a
/// short horizon) leans toward Skip, which is safe (the ceiling trigger still
/// fires if the view keeps growing). A zero remaining_turns or zero shrink
/// always skips.
pub fn economy_decision(estimate: CompactionEstimate, cost: &ProviderCost) -> EconomyDecision {
    let old = estimate.old_tokens as f64;
    let new = estimate.new_tokens as f64;
    let remaining = estimate.remaining_turns as f64;

    let shrink = (old - new).max(0.0);
    if shrink <= 0.0 {
        return EconomyDecision {
            compact: false,
            reason: EconomyReason::NoShrink,
            projected_savings: 0.0,
            rewrite_cost: 0.0,
            summarizer_cost: 0.0,
            clear_at_least: 0.0,
        };
    }
    if remaining <= 0.0 {
        return EconomyDecision {
            compact: false,
            reason: EconomyReason::NoHorizon,
            projected_savings: 0.0,
            rewrite_cost: cost.cache_write_5m * new,
            summarizer_cost: summarizer_cost(estimate, cost),
            clear_at_least: f64::INFINITY,
        };
    }

    // The savings: the cleared prefix is re-read from the cache each
    // remaining turn, so the removed reads cost the cache-read rate.
    let cache_read_saving = cost.cache_read;
    let projected_savings = cache_read_saving * shrink * remaining;
    // The rewrite: re-writing the compacted prefix at the write premium.
    let rewrite_cost = cost.cache_write_5m * new;
    let summarizer_cost = summarizer_cost(estimate, cost);
    let total_cost = rewrite_cost + summarizer_cost;

    // The clear_at_least floor: the minimum shrink that breaks even on the
    // rewrite cost over the horizon. DERIVED from the same rates so it
    // cannot disagree with the breakeven gate.
    let clear_at_least = if cache_read_saving > 0.0 {
        (rewrite_cost / (cache_read_saving * remaining)).max(0.0)
    } else {
        f64::INFINITY
    };

    let compact = projected_savings > total_cost && shrink >= clear_at_least;
    let reason = if !compact {
        if shrink < clear_at_least {
            EconomyReason::BelowClearFloor
        } else {
            EconomyReason::BelowBreakeven
        }
    } else {
        EconomyReason::Economy
    };
    EconomyDecision {
        compact,
        reason,
        projected_savings,
        rewrite_cost,
        summarizer_cost,
        clear_at_least,
    }
}

/// The summarizer's cost: with a briefed summary the shared cached prefix
/// reads at the cache-read rate and only the appended instruction tail bills
/// at the input rate; a cold cache or a batched fallback bills the whole
/// folded span at the input rate, plus the summary text at the output rate.
/// A live estimate assumes the shared call succeeds; a fallback after a
/// failed shared call bills the folded span again at input, which this gate
/// does not model.
fn summarizer_cost(estimate: CompactionEstimate, cost: &ProviderCost) -> f64 {
    let input_cost = if estimate.shared_prefix_live {
        (estimate.summarizer_input_tokens as f64) * cost.cache_read
            + (estimate.instruction_tail_tokens as f64) * cost.input
    } else {
        (estimate.summarizer_input_tokens as f64) * cost.input
    };
    input_cost + (estimate.summarizer_output_tokens as f64) * cost.output
}

impl Runner {
    /// Whether this request should compact before it is sent.
    ///
    /// A view past the force threshold compacts at any step of a turn. The
    /// economy band compacts only when the caller allows it: at the turn's
    /// first step, or while the provider's cache is dead. A lossy compaction
    /// in the middle of a turn's tool loop would drop the context the model
    /// is working from, so it waits for a natural boundary.
    pub(crate) fn compaction_due(
        &self,
        conservative_input_tokens: u32,
        window: u32,
        remaining_turns: u32,
        static_overhead_tokens: u32,
        soft_allowed: bool,
    ) -> bool {
        if remaining_turns == 0 || self.compaction_suppression() != CompactionSuppression::None {
            return false;
        }
        if conservative_input_tokens > force_threshold(window) {
            return true;
        }
        if !soft_allowed || conservative_input_tokens <= economy_threshold(window) {
            return false;
        }
        let mut estimate = estimate_compaction(
            conservative_input_tokens,
            u64::from(remaining_turns),
            static_overhead_tokens,
        );
        let live = self.cached_prefix.cache_live() && self.summarizer_is_llm();
        estimate.shared_prefix_live = live;
        estimate.instruction_tail_tokens = shared_prefix::instruction_tail_tokens();
        if live {
            // The shared call re-reads the whole assembled prefix from the
            // cache, not only the span the summary folds.
            estimate.summarizer_input_tokens = estimate.old_tokens;
        }
        economy_decision(estimate, &self.cost_model.cost()).compact
    }
}

#[cfg(test)]
mod tests;
