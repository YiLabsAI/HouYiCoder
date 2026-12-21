use super::occupancy::effective_occupancy;
use super::*;
use houyicoder_context::{CheckpointId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::llm::UsageProvenance;
use houyicoder_resilience::resource_breaker::{ResourceBreaker, ResourceBreakerConfig, SpawnEvent};
use houyicoder_session::SessionStore;
use std::sync::Mutex;
use std::time::Duration;

use crate::agent::Runner;
use crate::agent::ToolRegistry;
use crate::agent::append::cache_break::CacheBreakBaseline;
use crate::agent::append::new_event;
use crate::agent::cache_liveness::{CACHE_TTL_MS, CacheLivenessRetentionPolicy};
use crate::agent::compaction::CompactionSuppression;
use crate::agent::compaction::pre_flight_threshold;
use crate::agent::context::prompt::date::{now_millis, utc_date_line_at};
use crate::agent::context::retention::{RetentionContext, RetentionPolicy};
use crate::agent::model_window::resolve_capabilities;
use crate::agent::runner_config::RunnerConfig;
use crate::agent::turn::outcome_counts::ToolOutcomeCounts;
use houyicoder_api::memory::{MemoryProvider, MemoryWriteOutcome};
use houyicoder_api::skill::SkillDescriptor;
use houyicoder_api::skill::SkillError;
use houyicoder_api::skill::SkillRegistry;
use houyicoder_api::skill::SkillSnapshot;
use houyicoder_api::undo::UndoHistory;
use houyicoder_api::undo::UndoOutcome;
use houyicoder_context::{
    CachedBlockDecision, MemoryEntry, MemoryError, MemoryOrigin, MemoryScope, MemoryType,
};
use houyicoder_protocol::llm::EffortLevel;
use houyicoder_protocol::llm::ModelCapabilities;
use houyicoder_provider::FakeProvider;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;

/// A measured value stays reported while the assembly estimate stays at or
/// below it; once the estimate exceeds it, the figure is reported as estimated.
#[test]
fn test_occupancy_estimate_above_measured() {
    let measured = OccupancyState {
        tokens: 12_000,
        source: OccupancySource::Measured,
    };
    let below = effective_occupancy(10_000, Some(measured));
    assert_eq!(below.tokens, 12_000);
    assert_eq!(below.source, OccupancySource::Measured);
    let equal = effective_occupancy(12_000, Some(measured));
    assert_eq!(equal.tokens, 12_000);
    assert_eq!(equal.source, OccupancySource::Measured);
    let above = effective_occupancy(14_000, Some(measured));
    assert_eq!(above.tokens, 14_000);
    assert_eq!(above.source, OccupancySource::Estimated);
    let first = effective_occupancy(9_000, None);
    assert_eq!(first.tokens, 9_000);
    assert_eq!(first.source, OccupancySource::Estimated);
}

fn usage(input: u32, output: u32, cache_read: u32) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input + output,
        non_cached_input_tokens: input - cache_read,
        cache_read_input_tokens: cache_read,
        cache_write_input_tokens: 0,
        reasoning_tokens: 0,
        ..Default::default()
    }
}

/// A logged turn as the session reader hands it back: the token figures the
/// endpoint reported plus whether each was reported at all.
fn logged_turn(
    session: SessionId,
    input: u64,
    output: u64,
    cache_read: u64,
    reported: bool,
) -> SessionLogEntry {
    new_event(
        session,
        SessionEvent::TurnUsage {
            turn: 1,
            call_in_turn: 1,
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: cache_read,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            model: "logged-model".into(),
            recovery: false,
            effort: None,
            input_reported: reported,
            cache_read_reported: reported,
            cache_write_reported: false,
            cas_recorded: false,
            compaction: false,
        },
    )
}

/// A runner that reopened a session continues that session's spend: the turns
/// its log already holds are part of the tally, so the parent half covers the
/// same session the delegated half does. Before this, a reopened session
/// reported only the turns it had run itself.
#[test]
fn test_seed_folds_logged_turns() {
    let session = SessionId::new();
    let logged = vec![
        logged_turn(session, 9_000, 400, 7_200, true),
        logged_turn(session, 3_000, 100, 2_400, true),
    ];
    let mut acc = UsageAccumulator::default();
    acc.seed_from_events(&logged, 0);
    let c = acc.cumulative();
    assert_eq!(c.input_tokens, 12_000, "the whole session's input");
    assert_eq!(c.output_tokens, 500);
    assert_eq!(c.cache_read_input_tokens, 9_600);
    assert_eq!(
        c.non_cached_input_tokens, 2_400,
        "the non-cached share of both turns"
    );
    assert_eq!(acc.last_input_tokens(), 3_000, "the newest logged turn");
    assert_eq!(
        c.cache_hit_rate(),
        Some(0.8),
        "every logged turn reported the parts the rate needs"
    );
}

/// Reopening a session restores the occupancy its last reported turn left, so
/// the first frame after resume shows a measured figure rather than a blank
/// gauge. A fresh session has no figure at all.
#[tokio::test]
async fn test_seed_restores_occupancy() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let fresh = runner.status_snapshot();
    assert_eq!(fresh.context_used_tokens, None);
    assert_eq!(fresh.context_source, None);
    assert_eq!(fresh.context_budget_tokens, 160_000);
    assert!(fresh.auto_compact_enabled);

    store
        .append(logged_turn(session, 9_000, 400, 7_200, true))
        .await
        .expect("the log accepts a turn");
    runner.seed_session_from_log(session);
    let snap = runner.status_snapshot();
    assert_eq!(snap.context_used_tokens, Some(9_400));
    assert_eq!(snap.context_source, Some(OccupancySource::Measured));
}

/// A log whose last effective event is a compaction boundary seeds the
/// boundary's post-compaction tokens plus the static prompt overhead as an
/// estimate, not a measured high-water mark.
#[tokio::test]
async fn test_seed_boundary_estimates() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    store
        .append(logged_turn(session, 9_000, 400, 7_200, true))
        .await
        .expect("the log accepts a turn");
    store
        .append(new_event(
            session,
            SessionEvent::CompactionBoundary {
                checkpoint: CheckpointId::new(),
                pre_tokens: 9_400,
                post_tokens: 2_000,
                duration_ms: None,
                origin: None,
            },
        ))
        .await
        .expect("the log accepts a boundary");
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);
    let snap = runner.status_snapshot();
    let used = snap.context_used_tokens.expect("boundary seeds occupancy");
    assert!(
        used > 2_000,
        "the static prompt overhead is added to the boundary tokens: {used}"
    );
    assert_eq!(snap.context_source, Some(OccupancySource::Estimated));
}

/// A figure with no provider report behind it stays an estimate: an
/// unreported turn does not replace it, so the gauge names it as estimated.
#[test]
fn test_unreported_keeps_estimate() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let adopted = runner.record_assembled_occupancy(12_000);
    assert_eq!(adopted.tokens, 12_000);
    assert_eq!(adopted.source, OccupancySource::Estimated);
    runner.usage.lock().expect("usage lock").record(&Usage {
        input_tokens: 40,
        output_tokens: 8,
        total_tokens: 48,
        provenance: UsageProvenance::default(),
        ..Default::default()
    });
    let snap = runner.status_snapshot();
    assert_eq!(snap.context_used_tokens, Some(12_000));
    assert_eq!(snap.context_source, Some(OccupancySource::Estimated));
}

/// A seeded unreported turn does not replace the measured occupancy a prior
/// reported turn left, matching the live accumulator's rule.
#[test]
fn test_seed_unreported_keeps_measured() {
    let session = SessionId::new();
    let reported = logged_turn(session, 9_000, 400, 7_200, true);
    let unreported = logged_turn(session, 1_000, 100, 0, false);
    let mut acc = UsageAccumulator::default();
    acc.seed_from_events(&[reported, unreported], 0);
    assert_eq!(
        acc.occupancy(),
        Some(OccupancyState {
            tokens: 9_400,
            source: OccupancySource::Measured,
        })
    );
}

/// Seeding walks the session log in page order: a boundary on an early page
/// is superseded by the reported turn that follows on a later page.
#[tokio::test]
async fn test_seed_pages_in_order() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    for i in 0..511 {
        store
            .append(new_event(
                session,
                SessionEvent::UserInput {
                    text: format!("turn {i}"),
                },
            ))
            .await
            .expect("the log accepts input");
    }
    store
        .append(new_event(
            session,
            SessionEvent::CompactionBoundary {
                checkpoint: CheckpointId::new(),
                pre_tokens: 9_400,
                post_tokens: 2_000,
                duration_ms: None,
                origin: None,
            },
        ))
        .await
        .expect("the log accepts a boundary");
    store
        .append(logged_turn(session, 9_000, 400, 7_200, true))
        .await
        .expect("the log accepts a turn");
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);
    let snap = runner.status_snapshot();
    assert_eq!(snap.context_used_tokens, Some(9_400));
    assert_eq!(snap.context_source, Some(OccupancySource::Measured));
}

/// A log written before the completeness flags existed reads as unreported, so
/// a seeded total leaves the cache account unknown rather than presenting the
/// recorded figures as a rate the log never carried.
#[test]
fn test_seed_unreported_turn_unknown() {
    let session = SessionId::new();
    let mut acc = UsageAccumulator::default();
    acc.seed_from_events(&[logged_turn(session, 1_000, 100, 800, false)], 0);
    let c = acc.cumulative();
    assert_eq!(c.input_tokens, 1_000, "the recorded figure still counts");
    assert_eq!(
        c.cache_hit_rate(),
        None,
        "an unreported turn leaves the rate unknown, not guessed"
    );
}

/// A fresh session's log holds no turn yet, so seedling it changes nothing:
/// the resumed path and the new-session path report the same empty tally.
#[test]
fn test_seed_log_without_usage() {
    let session = SessionId::new();
    let log = vec![
        new_event(
            session,
            SessionEvent::UserInput {
                text: "first".into(),
            },
        ),
        new_event(
            session,
            SessionEvent::RunCompleted {
                ms: Some(5),
                outcome: None,
                reasoning_ms: None,
                completed_at_ms: None,
            },
        ),
    ];
    let mut acc = UsageAccumulator::default();
    acc.seed_from_events(&log, 0);
    assert_eq!(acc.cumulative().input_tokens, 0);
    assert_eq!(acc.last_input_tokens(), 0);
    assert_eq!(acc.tool_calls(), 0, "the tool counters stay per-run");
}

/// A reopened session's per-model rows cover the turns its log holds, the
/// same span the cumulative covers: a pane reads the two figures side by side,
/// so seeding one and not the other would show one session's header above
/// another session's rows.
#[tokio::test]
async fn test_seed_covers_by_model() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    store
        .append(logged_turn(session, 9_000, 400, 7_200, true))
        .await
        .expect("the log accepts a turn");
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);
    let rows = runner.by_model_usage();
    assert_eq!(rows.len(), 1, "the logged model has a row");
    assert_eq!(rows[0].0, "logged-model");
    assert_eq!(rows[0].1.input_tokens, 9_000, "the row covers the log");
    assert_eq!(rows[0].1.cache_read_tokens, 7_200);
    assert_eq!(
        runner.status_snapshot().cumulative_usage.input_tokens,
        9_000,
        "the header covers the turn the rows cover"
    );
}

/// A clear restarts both figures of the panel the host resets, so the cleared
/// session is not offset against the rows of the session before it.
#[tokio::test]
async fn test_reset_drops_by_model() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    store
        .append(logged_turn(session, 9_000, 400, 7_200, true))
        .await
        .expect("the log accepts a turn");
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);
    runner.reset_usage();
    assert!(
        runner.by_model_usage().is_empty(),
        "the rows start over with the cumulative"
    );
    let cleared = runner.status_snapshot();
    assert_eq!(cleared.cumulative_usage.input_tokens, 0);
    assert_eq!(cleared.context_used_tokens, None, "the gauge hides");
    assert_eq!(cleared.context_source, None);
    runner.reset_measurement();
    assert!(runner.last_measurement().is_none());
}

#[test]
fn test_accumulator_sums_seven_fields() {
    let mut acc = UsageAccumulator::default();
    acc.record(&usage(100, 50, 80));
    acc.record(&usage(200, 30, 120));
    let c = acc.cumulative();
    assert_eq!(c.input_tokens, 300);
    assert_eq!(c.output_tokens, 80);
    assert_eq!(c.total_tokens, 380);
    assert_eq!(c.cache_read_input_tokens, 200);
    assert_eq!(c.non_cached_input_tokens, 100); // (100-80)+(200-120)
    // last_input tracks the final response, not the sum.
    assert_eq!(acc.last_input_tokens(), 200);
}

#[test]
fn test_accumulator_reset_clears_tally() {
    let mut acc = UsageAccumulator::default();
    acc.record(&usage(100, 50, 0));
    assert_eq!(acc.cumulative().input_tokens, 100);
    acc.reset();
    assert_eq!(acc.cumulative().input_tokens, 0, "reset clears the tally");
    assert_eq!(acc.last_input_tokens(), 0);
}

/// The cumulative cache account is complete only while every folded turn
/// reported input and cache-read; one unreported part turns the whole tally
/// unknown rather than a silently partial rate.
#[test]
fn test_accumulator_folds_provenance() {
    let complete = Usage {
        input_tokens: 1000,
        cache_read_input_tokens: 800,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: false,
        },
        ..Default::default()
    };
    let unreported = Usage {
        input_tokens: 500,
        cache_read_input_tokens: 0,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: false,
            cache_write_reported: false,
        },
        ..Default::default()
    };
    let mut acc = UsageAccumulator::default();
    acc.record(&complete);
    assert_eq!(acc.cumulative().cache_hit_rate(), Some(0.8));
    acc.record(&unreported);
    assert_eq!(
        acc.cumulative().cache_hit_rate(),
        None,
        "an unreported part makes the total rate unknown"
    );
}

#[test]
fn test_record_tool_counts() {
    // ok = returned a value (not an error payload). The /context tool
    // tally splits calls into success vs error so the user sees failures.
    let mut acc = UsageAccumulator::default();
    acc.record_tool(true);
    acc.record_tool(true);
    acc.record_tool(false);
    assert_eq!(acc.tool_calls(), 3);
    assert_eq!(acc.tool_success(), 2);
    assert_eq!(acc.tool_errors(), 1);
    // reset clears tool tallies too (a new session starts at zero).
    acc.reset();
    assert_eq!(acc.tool_calls(), 0);
    assert_eq!(acc.tool_success(), 0);
    assert_eq!(acc.tool_errors(), 0);
}

#[test]
fn test_record_tool_batch_sums() {
    // resolve_turn counts a partition batch then records under one lock;
    // successive batches accumulate across turns.
    let mut acc = UsageAccumulator::default();
    acc.record_tool_batch(&ToolOutcomeCounts {
        calls: 10,
        ok: 7,
        err: 3,
        refused: 0,
    });
    acc.record_tool_batch(&ToolOutcomeCounts {
        calls: 5,
        ok: 3,
        err: 0,
        refused: 2,
    });
    assert_eq!(acc.tool_calls(), 15);
    assert_eq!(acc.tool_success(), 10);
    assert_eq!(acc.tool_errors(), 3);
    assert_eq!(acc.tool_refused(), 2);
}

/// The batch's counts are read back as one value, so a snapshot cannot pair
/// a call total from one moment with a refusal count from another.
#[test]
fn test_tool_counts_round_trip() {
    let mut acc = UsageAccumulator::default();
    acc.record_tool_batch(&ToolOutcomeCounts {
        calls: 4,
        ok: 1,
        err: 1,
        refused: 2,
    });
    let counts = acc.tool_counts();
    assert_eq!(
        (counts.calls, counts.ok, counts.err, counts.refused),
        (4, 1, 1, 2)
    );
}

/// A delegation tool result carries the child's usage, but it is written when
/// the tool returns: before a background child has run, and without a block
/// when an interrupted one gives up. Folding it into the tally therefore
/// understates the session, so the append path leaves the tally alone and the
/// durable return stays the one complete record.
#[tokio::test]
async fn test_delegation_result_not_folded() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let session = SessionId::new();
    store
        .append(new_event(
            session,
            SessionEvent::ToolCall {
                call_id: "c1".into(),
                tool: "agent".into(),
                input: serde_json::json!({}),
            },
        ))
        .await
        .unwrap();
    let output = serde_json::json!({
        "status": "completed",
        "usage": {
            "input_tokens": 500,
            "output_tokens": 40,
            "cache_read_input_tokens": 100,
        },
    });
    runner
        .append_tool_result(session, "c1".into(), "agent", output, 0)
        .await
        .unwrap();
    let snap = runner.status_snapshot();
    assert_eq!(
        snap.cumulative_usage.input_tokens, 0,
        "a delegation tool result must not move the session tally"
    );
    assert_eq!(snap.cumulative_usage.output_tokens, 0);
    assert_eq!(
        snap.last_input_tokens, 0,
        "and it must not claim the parent window either"
    );
}

/// redundancy_snapshot returns the tracker's flagged calls (empty for a
/// fresh runner with no redundant calls flagged). Pins the /trajectory
/// redundant-section data source.
#[test]
fn test_redundancy_snapshot_empty() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "stub-model".into(),
            ..RunnerConfig::default()
        },
    );
    assert!(
        runner.redundancy_snapshot().is_empty(),
        "fresh runner flags no redundant calls"
    );
}

#[test]
fn test_snapshot_reports_breaker() {
    // A breaker that trips on a single oversized End.
    let breaker = Arc::new(ResourceBreaker::new(ResourceBreakerConfig {
        aggregate_cpu_budget_secs: 10,
        ..ResourceBreakerConfig::default()
    }));
    breaker.record(SpawnEvent::Start { proc_count: 1 });
    breaker.record(SpawnEvent::End {
        cpu_secs: 11,
        proc_count: 1,
        exceeded_budget: false,
        wall_elapsed: Duration::from_secs(1),
        probe: None,
    });
    // Build a runner carrying the breaker + a primed accumulator.
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "stub-model".into(),
            ..RunnerConfig::default()
        },
    )
    .with_breaker(breaker);
    // Prime the accumulator as the drive loop would.
    runner
        .usage
        .lock()
        .unwrap()
        .record(&usage(12_400, 9_100, 10_000));
    let snap = runner.status_snapshot();
    assert_eq!(snap.model, "stub-model");
    // The breaker state is rendered as a status label, not the resilience
    // enum — the host never names the type. Trip reason arrives as a
    // pre-rendered string carrying the AggregateCpuExceeded figures.
    assert_eq!(snap.breaker_state, Some("Open"));
    assert!(matches!(
        snap.breaker_reason.as_deref(),
        Some(s) if s.contains("AggregateCpuExceeded") && s.contains("11s") && s.contains("10s")
    ));
    // Open with cool-down unelapsed: a remaining duration is reported.
    assert!(snap.breaker_cool_down.is_some());
    assert_eq!(snap.cumulative_usage.input_tokens, 12_400);
    assert_eq!(snap.last_input_tokens, 12_400);
    assert_eq!(snap.context_window, 200_000); // FakeProvider default caps.
}

/// A poisoned usage lock reports zeros instead of propagating a second panic
/// into the render path: the host still renders a status line after a writer
/// panicked, claiming no tool outcomes it cannot read.
#[test]
fn test_poisoned_usage_reports_zero() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let usage = runner.usage.clone();
    let panicked = thread::spawn(move || {
        let _guard = usage.lock().expect("the accumulator lock");
        panic!("a writer panicked while holding the accumulator");
    })
    .join();
    assert!(panicked.is_err(), "the writer poisoned the lock");
    let snap = runner.status_snapshot();
    assert_eq!(snap.tool_calls, 0);
    assert_eq!(snap.tool_success, 0);
    assert_eq!(snap.tool_errors, 0);
    assert_eq!(snap.tool_refused, 0);
    assert_eq!(snap.cumulative_usage.input_tokens, 0);
    assert_eq!(snap.last_input_tokens, 0);
}

#[test]
fn test_snapshot_omits_absent_breaker() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let snap = runner.status_snapshot();
    assert!(snap.breaker_state.is_none());
    assert!(snap.breaker_reason.is_none());
    assert_eq!(snap.last_input_tokens, 0);
}

#[test]
fn test_snapshot_reflects_model_switch() {
    // After set_model, status_snapshot must read the live active_model and
    // the window that model resolves to, not the static config.model and
    // provider-caps values a pre-switch read would see. A switch to a
    // catalog model with a different window must surface both fields.
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "stub-model".into(),
            ..RunnerConfig::default()
        },
    );
    let before = runner.status_snapshot();
    assert_eq!(before.model, "stub-model");
    assert_eq!(
        before.context_window, 200_000,
        "no-signal model trusts provider caps"
    );
    assert_eq!(
        before.context_budget_tokens, 160_000,
        "the budget is four fifths of a 200k window"
    );
    assert!(before.auto_compact_enabled);
    runner.set_model("glm-5.2".into());
    let after = runner.status_snapshot();
    assert_eq!(
        after.model, "glm-5.2",
        "snapshot reads active_model, not config.model"
    );
    // One chain for display and request: the family table (glm-5.2 => 1M)
    // outranks the provider's non-zero window, because a provider-declared
    // window is one source, not an override. FakeProvider reports 200K; the
    // catalog knows the model and wins.
    assert_eq!(
        after.context_window, 1_000_000,
        "catalog family table wins over provider window"
    );
    assert_eq!(
        after.context_budget_tokens, 320_000,
        "a 1M window caps the budget at the fixed compaction ceiling"
    );
    runner.set_compaction_suppression(CompactionSuppression::Sticky);
    let sticky = runner.status_snapshot();
    let caps = resolve_capabilities(
        "glm-5.2",
        ModelCapabilities::default(),
        runner
            .catalog_resolver
            .as_deref()
            .and_then(|r| r.catalog_context_window("glm-5.2")),
    );
    assert_eq!(
        sticky.context_budget_tokens,
        pre_flight_threshold(1_000_000, caps.max_output_tokens),
        "suppressed auto-compaction reports the pre-flight threshold"
    );
    assert!(!sticky.auto_compact_enabled);
}

/// active_effort starts None (follow the resolution chain) and set_effort
/// swaps it sticky for the session. The next request carries the new
/// level; None reverts to auto.
#[test]
fn test_set_effort_swaps_pick() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    assert!(
        runner.active_effort().is_none(),
        "fresh runner follows the resolution chain"
    );
    runner.set_effort(Some(EffortLevel::High));
    assert_eq!(runner.active_effort(), Some(EffortLevel::High));
    runner.set_effort(None);
    assert!(
        runner.active_effort().is_none(),
        "None reverts to the resolution chain"
    );
}

/// hooks_list returns empty when no hook registry is wired (the
/// common case for tests + stub runners).
#[test]
fn test_hooks_list_without_registry() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    assert!(runner.hooks_list().is_empty());
}

/// skills_snapshot returns empty when no skill registry is wired (the
/// common case for tests + stub runners), so the /skills pane renders
/// an empty list rather than panicking on the None.
#[test]
fn test_skills_snapshot_without_registry() {
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    assert!(runner.skills_snapshot().is_empty());
}

/// skills_snapshot returns the registry's model-invocable list, so the
/// /skills pane surfaces the same descriptors the turn-entry listing
/// step attaches. Order + fields pass through unchanged.
#[test]
fn test_skills_snapshot_lists_registry() {
    struct SnapshotStubRegistry;
    impl SkillRegistry for SnapshotStubRegistry {
        fn list_model_invocable(&self) -> Vec<SkillDescriptor> {
            Vec::new()
        }
        fn list_with_origin(&self) -> Vec<SkillSnapshot> {
            vec![
                SkillSnapshot {
                    descriptor: SkillDescriptor {
                        name: "pdf-export".into(),
                        description: "export chat to pdf".into(),
                        when_to_use: None,
                        argument_hint: None,
                        disable_model_invocation: false,
                        user_invocable: true,
                        body_token_estimate: 320,
                        allowed_tools: Vec::new(),
                        allowed_mach_services: Vec::new(),
                        allow_app_launch: false,
                    },
                    origin: "user".into(),
                    usage: Default::default(),
                },
                SkillSnapshot {
                    descriptor: SkillDescriptor {
                        name: "internal-only".into(),
                        description: "host-restricted".into(),
                        when_to_use: None,
                        argument_hint: None,
                        disable_model_invocation: true,
                        user_invocable: false,
                        body_token_estimate: 80,
                        allowed_tools: Vec::new(),
                        allowed_mach_services: Vec::new(),
                        allow_app_launch: false,
                    },
                    origin: "project".into(),
                    usage: Default::default(),
                },
            ]
        }
        fn find(&self, _: &str) -> Option<SkillDescriptor> {
            None
        }
        fn prepare_body(
            &self,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<String, SkillError> {
            Err(SkillError::NotFound(String::new()))
        }
    }
    let runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    )
    .with_skill_registry(Arc::new(SnapshotStubRegistry));
    let snap = runner.skills_snapshot();
    assert_eq!(snap.len(), 2);
    assert_eq!(snap[0].descriptor.name, "pdf-export");
    assert_eq!(snap[0].descriptor.body_token_estimate, 320);
    assert_eq!(snap[0].origin, "user");
    assert_eq!(snap[1].descriptor.name, "internal-only");
    assert!(snap[1].descriptor.disable_model_invocation);
    assert_eq!(snap[1].origin, "project");
}

/// memory_forget maps the protocol scope label to a MemoryScope and routes the
/// delete via delete_memory_in_scope (so a /memory pane d-action on a
/// project row hits the project root, not just the auto copy). A recording
/// mock captures the scope arg so the label-to-enum mapping + the dispatch
/// are both covered.
#[test]
fn test_memory_forget_routes_scope() {
    struct RecordingMemory {
        deletes: Arc<Mutex<Vec<(String, MemoryScope)>>>,
    }
    impl MemoryProvider for RecordingMemory {
        fn write_in_scope(
            &self,
            _: MemoryEntry,
            _scope: MemoryScope,
            _session_id: Option<&str>,
        ) -> Result<MemoryWriteOutcome, MemoryError> {
            Ok(MemoryWriteOutcome::Created)
        }
        fn delete_memory_in_scope(
            &self,
            key: &str,
            scope: MemoryScope,
            _requester: MemoryOrigin,
        ) -> Result<(), MemoryError> {
            self.deletes.lock().unwrap().push((key.to_string(), scope));
            Ok(())
        }
    }
    let deletes = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(RecordingMemory {
        deletes: deletes.clone(),
    });
    // Exercise the mock methods so the stub has no dead code.
    drop(provider.rank_candidates("", &HashSet::new()));
    drop(provider.write_in_scope(
        MemoryEntry::new("k", "c", MemoryType::Project),
        MemoryScope::Auto,
        None,
    ));
    let mut runner = Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.memory.install_provider(provider);
    runner.memory_forget("k", "project").unwrap();
    let captured = deletes.lock().unwrap().clone();
    assert_eq!(captured.len(), 1, "delete routed once");
    assert_eq!(captured[0].0, "k", "key forwarded");
    assert_eq!(
        captured[0].1,
        MemoryScope::Project,
        "project label mapped to Project scope"
    );
    // An unknown label falls back to Auto (the single-root behavior) so a
    // bad client label never panics the dispatch path.
    runner.memory_forget("k2", "nonsense").unwrap();
    assert_eq!(
        deletes.lock().unwrap().last().unwrap().1,
        MemoryScope::Auto,
        "unknown label falls back to Auto"
    );
}

mod status_override;

/// A logged turn on a named model, for the restore tests that need to move
/// the model between two turns.
fn logged_turn_on(session: SessionId, model: &str, cache_read: u64) -> SessionLogEntry {
    new_event(
        session,
        SessionEvent::TurnUsage {
            turn: 1,
            call_in_turn: 1,
            input_tokens: 1_000,
            output_tokens: 10,
            cache_read_input_tokens: cache_read,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            model: model.into(),
            recovery: false,
            effort: None,
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: false,
            cas_recorded: false,
            compaction: false,
        },
    )
}

fn decisions(rows: &[(&str, &str)], model: &str) -> SessionEvent {
    SessionEvent::CacheDecisions {
        decisions: rows
            .iter()
            .map(|(block_ref, decision)| CachedBlockDecision {
                block_ref: (*block_ref).into(),
                decision: (*decision).into(),
            })
            .collect(),
        model: model.into(),
    }
}

/// A compaction pass in the log adds its spend to a reopened session's tally
/// but is not the window footprint the last turn presented.
#[test]
fn test_seed_compaction_keeps_footprint() {
    let session = SessionId::new();
    let mut pass = logged_turn(session, 900, 40, 0, true);
    if let SessionEvent::TurnUsage {
        compaction: marked, ..
    } = &mut pass.event
    {
        *marked = true;
    }
    let logged = vec![logged_turn(session, 9_000, 400, 7_200, true), pass];
    let mut acc = UsageAccumulator::default();
    acc.seed_from_events(&logged, 0);
    assert_eq!(
        acc.cumulative().input_tokens,
        9_900,
        "the pass's spend joins the account"
    );
    assert_eq!(
        acc.last_input_tokens(),
        9_000,
        "the window footprint stays the last turn's"
    );
}

/// A compaction pass in the log is not a turn call, so a reopened session
/// seeds its cache baseline from the last in-turn usage and keeps the
/// provider's evidence that the prefix is still cached.
#[tokio::test]
async fn test_seed_skips_compaction_usage() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    store
        .append(logged_turn(session, 9_000, 400, 7_200, true))
        .await
        .expect("the log accepts a turn");
    let mut pass = logged_turn(session, 900, 40, 0, true);
    if let SessionEvent::TurnUsage {
        compaction: marked, ..
    } = &mut pass.event
    {
        *marked = true;
    }
    store.append(pass).await.expect("the log accepts the pass");
    let runner = Runner::new(
        store,
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);

    assert!(
        runner.cached_prefix().cache_live(),
        "the pass's zero cache read must not erase the turn's live prefix"
    );
    assert_eq!(runner.cached_prefix().last_cache_read_tokens(), 7_200);
}

/// A reopened session restores the cache baseline and the frozen decisions
/// its log holds, so its first request can reuse the bytes the previous
/// process sent. The date line derives from the session epoch, not the reopen
/// clock, so the system prompt half of that prefix stays identical too.
#[tokio::test]
async fn test_seed_restores_cached_prefix() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let mut turn = logged_turn(session, 9_000, 400, 7_200, true);
    // An old stamp catches a seed that freezes today's date line before the
    // session epoch is restored.
    turn.ts = 1_577_836_800_000;
    let epoch = turn.ts;
    store.append(turn).await.expect("the log accepts a turn");
    store
        .append(new_event(
            session,
            decisions(
                &[("h1", "materialize"), ("h2", "summarize")],
                "logged-model",
            ),
        ))
        .await
        .expect("the log accepts a decision map");
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);

    assert!(runner.cached_prefix().cache_live());
    assert_eq!(runner.cached_prefix().last_cache_read_tokens(), 7_200);
    assert_eq!(
        runner.cached_prefix().last_completion_ts(),
        epoch,
        "the break detector's clock is restored with the baseline"
    );
    let rows = runner.cached_prefix().decision_snapshot();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].block_ref, "h1");
    assert_eq!(rows[0].decision, "materialize");
    assert_eq!(rows[1].decision, "summarize");
    assert_eq!(
        *runner
            .cache_break_baseline
            .lock()
            .expect("break baseline lock"),
        CacheBreakBaseline {
            prev_input: Some(9_000),
            prev_cache_read: Some(7_200),
            has_seen_hit: true,
        },
        "the break detector starts from the last reported reading"
    );
    assert_eq!(runner.context_builder.epoch_start_ms(), epoch);
    let date = runner
        .context_builder
        .frozen_prompt(Path::new("."))
        .date_line()
        .to_string();
    assert_eq!(
        date,
        utc_date_line_at(epoch),
        "the date line is the epoch's, not the reopen clock's"
    );
}

/// A decision map written before a model switch describes a prefix the
/// current model never cached, so the restore drops it.
#[tokio::test]
async fn test_seed_drops_other_model() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    store
        .append(logged_turn_on(session, "first-model", 7_200))
        .await
        .expect("the log accepts a turn");
    store
        .append(new_event(
            session,
            decisions(&[("h1", "materialize")], "first-model"),
        ))
        .await
        .expect("the log accepts a decision map");
    store
        .append(logged_turn_on(session, "second-model", 0))
        .await
        .expect("the log accepts the switched turn");
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);
    assert!(
        runner.cached_prefix().decision_snapshot().is_empty(),
        "a map from another model is not restored"
    );
}

/// A clear boundary drops the decisions written before it; the restore must
/// not resurrect a prefix the user cleared.
#[tokio::test]
async fn test_seed_drops_before_clear() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    store
        .append(logged_turn(session, 1_000, 10, 800, true))
        .await
        .expect("the log accepts a turn");
    store
        .append(new_event(
            session,
            decisions(&[("h1", "materialize")], "logged-model"),
        ))
        .await
        .expect("the log accepts a decision map");
    store
        .append(new_event(
            session,
            SessionEvent::ContextCleared { prior_turn: 1 },
        ))
        .await
        .expect("the log accepts a clear");
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    runner.seed_session_from_log(session);
    assert!(
        runner.cached_prefix().decision_snapshot().is_empty(),
        "a cleared prefix restores no decisions"
    );
}

/// A decision write is persisted once, on the turn that changed it. A steady
/// turn appends no second map.
#[tokio::test]
async fn test_turn_records_dirty() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(runner.cached_prefix()));
    let ctx = RetentionContext {
        age_in_turns: 0,
        is_superseded: false,
        block_ref: Some("h1"),
        stored_bytes: None,
        logged_result_tokens: None,
        assembly_id: 1,
        mutating: true,
    };
    let _ = policy.decide(&ctx);

    runner
        .append_turn_usage(session, "logged-model", &usage(100, 10, 80), false, None)
        .await
        .expect("the usage turn is appended");
    let events = store.replay(session).await.expect("the log replays");
    let maps: Vec<(&[CachedBlockDecision], &str)> = events
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::CacheDecisions { decisions, model } => {
                Some((decisions.as_slice(), model.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(maps.len(), 1, "one map for the changed decision");
    assert_eq!(maps[0].0.len(), 1);
    assert_eq!(maps[0].0[0].block_ref, "h1");
    assert_eq!(maps[0].0[0].decision, "materialize");
    assert_eq!(maps[0].1, "logged-model");

    runner
        .append_turn_usage(session, "logged-model", &usage(100, 10, 80), false, None)
        .await
        .expect("the second usage turn is appended");
    let count = store
        .replay(session)
        .await
        .expect("the log replays")
        .iter()
        .filter(|entry| matches!(entry.event, SessionEvent::CacheDecisions { .. }))
        .count();
    assert_eq!(count, 1, "a steady turn writes no second map");
}

/// A reopened session has no prefix hash from this process, but the restored
/// completion clock can still name an idle gap past the provider TTL.
#[tokio::test]
async fn test_resume_names_idle_break() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let old = now_millis().saturating_sub(CACHE_TTL_MS + 1_000);
    runner.cached_prefix().seed_turn(old, Some(5_000));
    runner
        .cache_break_baseline
        .lock()
        .expect("break baseline lock")
        .record(5_000, 5_000);
    let zero = Usage {
        input_tokens: 5_000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    };
    runner
        .append_turn_usage(session, "logged-model", &zero, false, None)
        .await
        .expect("the usage turn is appended");
    let events = store.replay(session).await.expect("the log replays");
    assert!(
        events.iter().any(|entry| matches!(
            &entry.event,
            SessionEvent::CacheBreak { cause, .. } if cause == "ttl-expired"
        )),
        "the restored clock names the idle gap"
    );
}

/// The production turn order records the usage before it advances the cache
/// state. If the cache state moved first, the break detector would compare
/// the seeded clock with itself and report unknown instead of the idle gap.
#[tokio::test]
async fn test_break_sees_seeded_clock() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let response = houyicoder_protocol::llm::CompletionResponse {
        output: vec![houyicoder_protocol::llm::OutputItem::Text {
            text: "done".into(),
        }],
        usage: Usage {
            input_tokens: 5_000,
            provenance: UsageProvenance {
                input_reported: true,
                cache_read_reported: true,
                ..UsageProvenance::default()
            },
            ..Usage::default()
        },
        model: "test".into(),
        finish_reason: None,
    };
    let runner = Runner::new(
        store.clone(),
        Arc::new(FakeProvider::new(vec![response])),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    let old = now_millis().saturating_sub(CACHE_TTL_MS + 1_000);
    runner.cached_prefix().seed_turn(old, Some(5_000));
    runner
        .cache_break_baseline
        .lock()
        .expect("break baseline lock")
        .record(5_000, 5_000);
    runner.run(session, "hello".into()).await.expect("the run");
    let events = store.replay(session).await.expect("the log replays");
    assert!(
        events.iter().any(|entry| matches!(
            &entry.event,
            SessionEvent::CacheBreak { cause, .. } if cause == "ttl-expired"
        )),
        "the break sees the seeded clock, so the usage is recorded first"
    );
}

#[tokio::test]
async fn test_undo_history_forwards() {
    struct RecordingUndo {
        depth: AtomicUsize,
        calls: Mutex<Vec<(&'static str, u64, u64)>>,
    }

    impl UndoHistory for RecordingUndo {
        fn undo_last(&self) -> UndoOutcome {
            if self.depth.swap(0, Ordering::SeqCst) > 0 {
                UndoOutcome::Restored("file".into())
            } else {
                UndoOutcome::Empty
            }
        }
        fn prune(&self, ttl_secs: u64, size_cap_bytes: u64) {
            self.calls
                .lock()
                .expect("calls")
                .push(("prune", ttl_secs, size_cap_bytes));
        }
        fn spawn_prune(&self, ttl_secs: u64, size_cap_bytes: u64) {
            self.calls
                .lock()
                .expect("calls")
                .push(("spawn", ttl_secs, size_cap_bytes));
        }
        fn depth(&self) -> usize {
            self.depth.load(Ordering::SeqCst)
        }
    }

    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let mut runner = Runner::new(
        store,
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    assert_eq!(runner.undo_depth(), 0);
    assert!(matches!(runner.undo_last(), UndoOutcome::Empty));
    runner.prune_snapshots();
    runner.spawn_prune_snapshots();

    let backend = Arc::new(RecordingUndo {
        depth: AtomicUsize::new(2),
        calls: Mutex::new(Vec::new()),
    });
    let undo: Arc<dyn UndoHistory> = backend.clone();
    runner.set_undo(undo);
    let runner = runner.with_snapshot_retention(120, 4096);
    runner.prune_snapshots();
    runner.spawn_prune_snapshots();
    assert_eq!(
        *backend.calls.lock().expect("calls"),
        vec![("prune", 120, 4096), ("spawn", 120, 4096)]
    );
    assert_eq!(runner.undo_depth(), 2);
    assert!(matches!(
        runner.undo_last(),
        UndoOutcome::Restored(ref description) if description == "file"
    ));
    assert_eq!(runner.undo_depth(), 0);
}
