//! Tests for this module.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use houyicoder_api::cost_model::{AnthropicCostModel, CostModelProvider};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::frontend::context::{
    ECONOMY_COMPACT_TOKENS, FORCE_COMPACT_TOKENS, economy_compact_threshold,
    force_compact_threshold,
};
use houyicoder_session::SessionStore;

use super::*;
use crate::agent::compaction::LlmSummarizer;
use crate::agent::runner_config::RunnerConfig;
use crate::agent::{Runner, ToolRegistry};
use crate::provider::test_support::FakeProvider;

fn anthropic() -> ProviderCost {
    AnthropicCostModel.cost()
}

#[test]
fn test_estimate_fold_ratio() {
    // After compaction the request is the static prompt plus the verbatim
    // tail; the summarizer re-bills the folded span at input + a tenth at
    // output.
    let p = estimate_compaction(150_000, 10, 40_000);
    assert_eq!(p.old_tokens, 150_000);
    assert_eq!(p.new_tokens, 48_000, "static prompt plus the tail");
    assert_eq!(p.summarizer_input_tokens, 102_000);
    assert_eq!(p.summarizer_output_tokens, 10_200);
    assert_eq!(p.remaining_turns, 10);
}

/// A static prompt larger than the whole view leaves nothing to fold: the
/// estimate never reports a new size above the old one.
#[test]
fn test_estimate_never_grows() {
    let p = estimate_compaction(10_000, 10, 40_000);
    assert_eq!(p.new_tokens, 10_000);
    assert_eq!(p.summarizer_input_tokens, 0);
}

/// The economy and force thresholds scale with the window up to their caps,
/// so a standard window keeps a proportional economy band and the 1M window
/// keeps its established 220k and 320k lines.
#[test]
fn test_limits_scale() {
    assert_eq!(
        economy_compact_threshold(200_000),
        120_000,
        "three fifths of a standard window"
    );
    assert_eq!(
        force_compact_threshold(200_000),
        160_000,
        "four fifths of a standard window"
    );
    assert_eq!(
        economy_compact_threshold(1_000_000),
        ECONOMY_COMPACT_TOKENS,
        "the economy cap"
    );
    assert_eq!(force_compact_threshold(1_000_000), FORCE_COMPACT_TOKENS);
}

#[test]
fn test_no_shrink_skips() {
    // old == new: nothing to save, skip.
    let dec = economy_decision(
        CompactionEstimate {
            old_tokens: 100_000,
            new_tokens: 100_000,
            remaining_turns: 10,
            summarizer_input_tokens: 0,
            summarizer_output_tokens: 0,
            shared_prefix_live: false,
            instruction_tail_tokens: 0,
        },
        &anthropic(),
    );
    assert!(!dec.compact);
    assert_eq!(dec.reason, EconomyReason::NoShrink);
}

#[test]
fn test_no_horizon_skips() {
    // remaining_turns 0: a compact is always a loss (nothing left to save).
    let dec = economy_decision(
        CompactionEstimate {
            old_tokens: 100_000,
            new_tokens: 30_000,
            remaining_turns: 0,
            summarizer_input_tokens: 0,
            summarizer_output_tokens: 0,
            shared_prefix_live: false,
            instruction_tail_tokens: 0,
        },
        &anthropic(),
    );
    assert!(!dec.compact);
    assert_eq!(dec.reason, EconomyReason::NoHorizon);
}

#[test]
fn test_economy_compacts_on_savings() {
    // A large shrink over many turns: the cached-read savings exceed the
    // rewrite + summarizer cost. Compact.
    let dec = economy_decision(
        CompactionEstimate {
            old_tokens: 150_000,
            new_tokens: 30_000,
            remaining_turns: 10,
            summarizer_input_tokens: 30_000,
            summarizer_output_tokens: 2_000,
            shared_prefix_live: false,
            instruction_tail_tokens: 0,
        },
        &anthropic(),
    );
    assert!(
        dec.compact,
        "should compact: savings={} cost={}",
        dec.projected_savings,
        dec.rewrite_cost + dec.summarizer_cost
    );
    assert_eq!(dec.reason, EconomyReason::Economy);
    // projected_savings = 0.1 × 120_000 × 10 = 120_000: the prefix was
    // re-read from the cache, so removing it saves the cache-read rate.
    assert!((dec.projected_savings - 120_000.0).abs() < 1e-6);
    // rewrite_cost = 1.25 × 30_000 = 37_500.
    assert!((dec.rewrite_cost - 37_500.0).abs() < 1e-6);
    // summarizer_cost = 30_000 × 1.0 + 2_000 × 5.0 = 40_000.
    assert!((dec.summarizer_cost - 40_000.0).abs() < 1e-6);
}

#[test]
fn test_short_horizon_skips_breakeven() {
    // The savings cover the rewrite (shrink >= clear_at_least) but not
    // the rewrite + summarizer (the summarizer cost pushes total above
    // savings). This is the BelowBreakeven case: compaction would
    // recover the rewrite but not the summary's own cost.
    let dec = economy_decision(
        CompactionEstimate {
            old_tokens: 130_000,
            new_tokens: 30_000,
            remaining_turns: 5,
            summarizer_input_tokens: 10_000,
            summarizer_output_tokens: 1_000,
            shared_prefix_live: false,
            instruction_tail_tokens: 0,
        },
        &anthropic(),
    );
    assert!(!dec.compact, "savings below total cost should skip");
    // projected_savings = 0.1 × 100_000 × 5 = 50_000; rewrite 37_500;
    // summarizer 15_000; total 52_500. 50_000 < 52_500 → skip. The shrink
    // (100_000) >= clear_at_least (75_000) so it is BelowBreakeven, not the
    // clear floor.
    assert_eq!(dec.reason, EconomyReason::BelowBreakeven);
}

#[test]
fn test_clear_at_least_derived() {
    // clear_at_least = rewrite_cost / (cache_read_saving × remaining).
    // Verify the derivation matches the formula (no magic constant).
    let dec = economy_decision(
        CompactionEstimate {
            old_tokens: 150_000,
            new_tokens: 30_000,
            remaining_turns: 10,
            summarizer_input_tokens: 0,
            summarizer_output_tokens: 0,
            shared_prefix_live: false,
            instruction_tail_tokens: 0,
        },
        &anthropic(),
    );
    let expected_clear = 37_500.0 / (0.1 * 10.0); // rewrite / (rate × remaining)
    assert!(
        (dec.clear_at_least - expected_clear).abs() < 1e-6,
        "clear_at_least derived: {} vs {}",
        dec.clear_at_least,
        expected_clear
    );
}

#[test]
fn test_thin_shrink_below_floor() {
    // A shrink below the clear_at_least floor is a net loss: even though
    // the breakeven math might pass (with a huge horizon), the floor
    // blocks a compaction that clears too little to recover the rewrite.
    let dec = economy_decision(
        CompactionEstimate {
            old_tokens: 30_100,
            new_tokens: 30_000,
            remaining_turns: 100,
            summarizer_input_tokens: 0,
            summarizer_output_tokens: 0,
            shared_prefix_live: false,
            instruction_tail_tokens: 0,
        },
        &anthropic(),
    );
    // shrink = 100; clear_at_least = 1.25×30_000 / (0.1×100) = 3_750.
    // 100 < 3_750 → below the floor.
    assert!(!dec.compact, "thin shrink below clear floor should skip");
    assert_eq!(dec.reason, EconomyReason::BelowClearFloor);
}

/// The horizon is capped, so raising the turn limit cannot inflate the
/// projected saving. The savings side counts a cache re-read per remaining
/// turn; without the cap, a limit raised to support long tasks multiplied that
/// count by the same factor and made every large view look worth compacting on
/// its first turn.
#[test]
fn test_horizon_capped() {
    let small = estimate_compaction(120_000, 10, 0);
    assert_eq!(small.remaining_turns, 10, "a short horizon is priced as is");

    let huge = estimate_compaction(120_000, 1_000, 0);
    assert_eq!(
        huge.remaining_turns, ECONOMY_HORIZON_CAP,
        "a limit of a thousand turns is not a thousand-turn payback window"
    );

    // The rest of the estimate does not move with the horizon: the same view
    // costs the same to compact however long the run has left.
    assert_eq!(small.old_tokens, huge.old_tokens);
    assert_eq!(small.new_tokens, huge.new_tokens);
    assert_eq!(small.summarizer_input_tokens, huge.summarizer_input_tokens);
}

/// A view past the force threshold compacts without the estimate at any
/// step; the economy band needs the caller's permission and a view worth
/// compacting; no turns left has nothing to pay.
#[tokio::test]
async fn test_compaction_gate() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("done")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    assert!(runner.compaction_due(330_000, 1_000_000, 10, 10_000, true));
    assert!(!runner.compaction_due(100_000, 1_000_000, 10, 10_000, true));
    assert!(!runner.compaction_due(330_000, 1_000_000, 0, 10_000, true));
    // A 200k window clears the force threshold at 160k and the economy gate
    // at 120k, leaving the estimate band between them.
    assert!(runner.compaction_due(161_000, 200_000, 10, 10_000, true));
    assert!(!runner.compaction_due(119_000, 200_000, 10, 10_000, true));
    // A large window between the thresholds consults the estimate; this
    // view cannot recover the summarizer cost, so it skips.
    let estimate = estimate_compaction(250_000, 10, 10_000);
    let expected = economy_decision(estimate, &anthropic()).compact;
    assert_eq!(
        runner.compaction_due(250_000, 1_000_000, 10, 10_000, true),
        expected,
        "the economy band runs the estimate"
    );
    // The same view mid-turn does not take the lossy path.
    assert!(
        !runner.compaction_due(250_000, 1_000_000, 10, 10_000, false),
        "the economy band waits for a turn boundary"
    );
    // The force threshold still fires mid-turn.
    assert!(runner.compaction_due(330_000, 1_000_000, 10, 10_000, false));
    runner.set_compaction_suppression(CompactionSuppression::Sticky);
    assert!(
        !runner.compaction_due(330_000, 1_000_000, 10, 10_000, true),
        "a suppressed session does not compact"
    );
}

/// A live shared prefix prices the summarizer's input at the cache-read rate
/// plus the instruction tail at the input rate; a cold cache or fallback
/// bills the whole input at the input rate.
#[test]
fn test_shared_prefix_summary_cost() {
    let live = CompactionEstimate {
        old_tokens: 150_000,
        new_tokens: 30_000,
        remaining_turns: 10,
        summarizer_input_tokens: 100_000,
        summarizer_output_tokens: 1_000,
        shared_prefix_live: true,
        instruction_tail_tokens: 100,
    };
    let cost = anthropic();
    let dec = economy_decision(live, &cost);
    // 100_000 × cache_read 0.1 + 100 × input 1.0 + 1_000 × output 5.0.
    let expected = 100_000.0 * cost.cache_read + 100.0 * cost.input + 1_000.0 * cost.output;
    assert!(
        (dec.summarizer_cost - expected).abs() < 1e-6,
        "shared live cost: {} vs {expected}",
        dec.summarizer_cost
    );
    let cold = CompactionEstimate {
        shared_prefix_live: false,
        ..live
    };
    let cold_dec = economy_decision(cold, &cost);
    let expected_cold = 100_000.0 * cost.input + 1_000.0 * cost.output;
    assert!(
        (cold_dec.summarizer_cost - expected_cold).abs() < 1e-6,
        "cold cost: {} vs {expected_cold}",
        cold_dec.summarizer_cost
    );
}

/// The live shared-prefix price applies only to the provider-backed
/// summarizer and covers the whole re-read prefix, so a view that is not
/// worth compacting cold becomes worth it when the cache is live.
#[tokio::test]
async fn test_live_price_follows_summarizer() {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64;
    let heuristic = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("done")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    heuristic.cached_prefix.seed_turn(now, Some(800));
    assert!(
        !heuristic.compaction_due(230_000, 500_000, 10, 10_000, true),
        "a heuristic summarizer never bills a shared prefix"
    );
    let provider = Arc::new(FakeProvider::text("done"));
    let llm = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        provider.clone(),
        ToolRegistry::new(),
        RunnerConfig::default(),
    )
    .with_summarizer(Arc::new(LlmSummarizer::new(provider, "test-model".into())));
    llm.cached_prefix.seed_turn(now, Some(800));
    assert!(
        llm.compaction_due(230_000, 500_000, 10, 10_000, true),
        "a live shared prefix prices the re-read at the cache rate"
    );
}
