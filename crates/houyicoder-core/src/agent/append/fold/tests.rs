//! Fold planning: when a batch runs, what it records, and what the assembly
//! serves once the decision is held.

use std::sync::Arc;

use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::path::Path;
use std::process::id;

use std::sync::atomic::{AtomicU32, Ordering};

use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_context::{
    CheckpointId, CheckpointManifest, ContextSnapshot, Disposition, EventId, SessionEvent,
    SessionId, SessionLogEntry, TurnGroup,
};
use houyicoder_memory::{InMemoryBackend, LocalFileBackend, SyncPolicy};
use houyicoder_protocol::llm::{InputItem, Usage, UsageProvenance};
use houyicoder_session::SessionStore;
use serde_json::{Map, Value};

use crate::agent::append::cache_break::now_millis;
use crate::agent::context::cache_liveness::CacheLivenessRetentionPolicy;
use crate::agent::context::retention::{AssemblyScope, RetentionPolicy};
use crate::agent::context::turn_group::assemble_model_input_with;
use crate::agent::obs_wire::record_turn;
use crate::agent::{ConversationSearchTool, Runner, ToolRegistry, runner_config::RunnerConfig};
use houyicoder_provider::FakeProvider;

fn ev(session: SessionId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

fn runner_on(model: &str) -> Arc<Runner> {
    Arc::new(Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("done")),
        ToolRegistry::new(),
        RunnerConfig {
            model: model.into(),
            ..RunnerConfig::default()
        },
    ))
}

fn runner() -> Arc<Runner> {
    runner_on("test")
}

/// A session whose first result is followed by rounds assistant messages, so
/// the result's age is exactly rounds. Each round carries a small result of
/// its own, below the fold threshold.
fn aged_result(session: SessionId, rounds: usize, result_len: usize) -> Vec<SessionLogEntry> {
    let mut events = vec![ev(session, SessionEvent::UserInput { text: "go".into() })];
    events.push(ev(
        session,
        SessionEvent::AssistantMessage {
            text: "starting".into(),
            thinking: None,
        },
    ));
    events.push(ev(
        session,
        SessionEvent::ToolCall {
            call_id: "big".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "cargo test"}),
        },
    ));
    events.push(ev(
        session,
        SessionEvent::ToolResult {
            call_id: "big".into(),
            output: serde_json::json!({"stdout": "x".repeat(result_len)}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        },
    ));
    for round in 0..rounds {
        events.push(ev(
            session,
            SessionEvent::AssistantMessage {
                text: format!("round {round}"),
                thinking: None,
            },
        ));
        let call = format!("small-{round}");
        events.push(ev(
            session,
            SessionEvent::ToolCall {
                call_id: call.clone(),
                tool: "read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            },
        ));
        events.push(ev(
            session,
            SessionEvent::ToolResult {
                call_id: call,
                output: serde_json::json!({"line": "ok"}),
                duration_ms: 1,
                started_at_ms: None,
                diff: None,
            },
        ));
    }
    events
}

/// An old result is folded once a batch is due, and the assembly serves the
/// compact stand-in while the call and its answer stay paired.
#[tokio::test]
async fn test_fold_aged_result() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 24, 8_192);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");

    assert!(
        runner.cached_prefix().payload_folded("result:big"),
        "the aged result is marked folded"
    );
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(runner.cached_prefix()));
    let items = assemble_model_input_with(
        &events,
        None,
        &policy,
        AssemblyScope {
            id: 1,
            mutating: true,
        },
    );
    let folded_form = items.iter().find_map(|item| match item {
        InputItem::ToolResult { call_id, output } if call_id == "big" => Some(output),
        _ => None,
    });
    let folded_form = folded_form.expect("the result still reaches the request");
    assert_eq!(
        folded_form["folded"], true,
        "the result is a folded form: {folded_form}"
    );
    assert!(
        folded_form["head"]
            .as_str()
            .is_some_and(|head| !head.is_empty()),
        "the head preview survives: {folded_form}"
    );
    let full = serde_json::to_string(&serde_json::json!({"stdout": "x".repeat(8_192)}))
        .expect("payload serializes")
        .len();
    let folded_len = serde_json::to_string(folded_form).expect("serialize").len();
    assert!(
        folded_len * 2 < full,
        "the folded form is under half the payload: {folded_len} against {full}"
    );
    let paired = items.iter().any(|item| {
        matches!(item, InputItem::Assistant { tool_calls, .. }
            if tool_calls.iter().any(|call| call.id == "big"))
    });
    assert!(paired, "the call stays paired with its folded answer");
}

/// A recent result is never folded, even when a batch is due.
#[tokio::test]
async fn test_fold_plan_skips_recent() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 0, 2_048);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "a result inside the protected rounds stays inline"
    );
}

/// While the prefix is live and recently used, no batch runs: the request
/// bytes must not change under a warm cache.
#[tokio::test]
async fn test_fold_waits_for_cache() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 24, 2_048);
    runner.cached_prefix().record_turn(now_millis(), 5_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "a live, recent prefix is left untouched"
    );
}

/// Two idle hours with a server-reported cache hit leave the prefix alone:
/// local elapsed time is not evidence that the provider dropped it.
#[tokio::test]
async fn test_idle_hit_waits() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 24, 2_048);
    let two_hours_ago = now_millis().saturating_sub(2 * 60 * 60 * 1_000);
    runner.cached_prefix().record_turn(two_hours_ago, 5_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "an idle prefix the server still caches keeps its bytes"
    );
    assert_eq!(
        fold_records(&runner, session),
        0,
        "no payload fold record is written while the cache is live"
    );
}

/// A reported collapse to zero opens the unconditional fold window on the
/// next step, so the fold follows the server's evidence rather than a clock.
#[tokio::test]
async fn test_collapse_opens_window() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 24, 2_048);
    runner.cached_prefix().record_turn(now_millis(), 5_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "a live prefix waits before folding"
    );
    runner.cached_prefix().record_turn(now_millis(), 0);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        runner.cached_prefix().payload_folded("result:big"),
        "the next step folds after a reported collapse to zero"
    );
    assert_eq!(
        fold_records(&runner, session),
        1,
        "the fold is recorded once for the collapsed prefix"
    );
}

/// A partial collapse window is consumed by an empty batch, so the next turn
/// does not inherit a stale fold trigger.
#[tokio::test]
async fn test_empty_turn_clears_pending() {
    let runner = runner();
    let session = SessionId::new();
    let young = aged_result(session, 0, 2_048);
    runner.cached_prefix().record_turn(now_millis(), 100_000);
    runner.cached_prefix().record_turn(now_millis(), 20_000);
    runner
        .plan_payload_folds(session, &young, "test")
        .await
        .expect("plan runs");
    assert_eq!(
        fold_records(&runner, session),
        0,
        "a young payload is not folded"
    );
    let aged = aged_result(session, 24, 2_048);
    runner
        .plan_payload_folds(session, &aged, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "the stale fold window does not survive the empty turn"
    );
}

/// A warm cache hit cancels a collapse-triggered fold window before the next
/// assembly, so an unrelated rewrite waits for an open window.
#[tokio::test]
async fn test_warm_hit_clears_pending() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 24, 2_048);
    runner.cached_prefix().record_turn(now_millis(), 100_000);
    runner.cached_prefix().record_turn(now_millis(), 20_000);
    runner.cached_prefix().record_turn(now_millis(), 80_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "a warm hit cancels the collapse fold window"
    );
    assert_eq!(fold_records(&runner, session), 0);
}

/// Old mutating-call arguments fold too, and the call's result keeps its
/// matching call id.
#[tokio::test]
async fn test_fold_plan_folds_args() {
    let runner = runner();
    let session = SessionId::new();
    let mut events = aged_result(session, 24, 2_048);
    events.insert(
        2,
        ev(
            session,
            SessionEvent::ToolCall {
                call_id: "edit-1".into(),
                tool: "edit".into(),
                input: serde_json::json!({
                    "path": "src/lib.rs",
                    "old_string": "a".repeat(1_500),
                    "new_string": "b".repeat(1_500),
                }),
            },
        ),
    );
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        runner.cached_prefix().payload_folded("args:edit-1"),
        "the old edit arguments are marked folded"
    );
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(runner.cached_prefix()));
    let items = assemble_model_input_with(
        &events,
        None,
        &policy,
        AssemblyScope {
            id: 2,
            mutating: true,
        },
    );
    let folded = items.iter().find_map(|item| match item {
        InputItem::Assistant { tool_calls, .. } => tool_calls
            .iter()
            .find(|call| call.id == "edit-1")
            .map(|call| call.input.clone()),
        _ => None,
    });
    let folded = folded.expect("the edit call reaches the request");
    assert_eq!(folded["path"], "src/lib.rs", "the field names survive");
    let folded_text = folded["old_string"].as_str().expect("the value is a note");
    assert!(
        folded_text.starts_with("[folded 1502 bytes, read original via conversation_search")
            && folded_text.contains("with event_id "),
        "the long field names the event to read: {folded_text}"
    );
    assert_eq!(folded["new_string"], folded["old_string"]);
    assert!(
        folded.get("folded").is_none(),
        "no boolean marker replaces the argument shape: {folded}"
    );
}

/// One turn's usage row for the model that ran it.
fn usage_ev(session: SessionId, turn: u32, model: &str) -> SessionLogEntry {
    ev(
        session,
        SessionEvent::TurnUsage {
            turn,
            call_in_turn: 1,
            input_tokens: 1_000,
            output_tokens: 10,
            cache_read_input_tokens: 0,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            model: model.into(),
            recovery: false,
            effort: None,
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: false,
            cas_recorded: true,
            compaction: false,
        },
    )
}

/// A block-decision map as the turn end writes it.
fn block_decisions(session: SessionId, model: &str) -> SessionLogEntry {
    ev(
        session,
        SessionEvent::CacheDecisions {
            decisions: vec![houyicoder_context::CachedBlockDecision {
                block_ref: "h1".into(),
                decision: "materialize".into(),
            }],
            model: model.into(),
        },
    )
}

/// The assembled items serialized, so two assemblies compare byte for byte.
fn assembled(events: &[SessionLogEntry], policy: &dyn RetentionPolicy) -> String {
    let items = assemble_model_input_with(
        events,
        None,
        policy,
        AssemblyScope {
            id: 9,
            mutating: true,
        },
    );
    serde_json::to_string(&items).expect("items serialize")
}

fn runner_over(root: &Path) -> Arc<Runner> {
    Arc::new(Runner::new(
        Arc::new(SessionStore::new(Box::new(
            LocalFileBackend::new(root.to_path_buf()).with_sync_policy(SyncPolicy::None),
        ))),
        Arc::new(FakeProvider::text("done")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            ..RunnerConfig::default()
        },
    ))
}

/// A resumed process restores the recorded decisions and serves the same
/// bytes, so the provider's cache prefix survives the restart. The log
/// carries the production order: the folds, then usage, then block tiers.
#[tokio::test]
async fn test_fold_survives_resume() {
    let root = temp_dir().join(format!("fold-resume-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let session = SessionId::new();
    let mut events = aged_result(session, 24, 2_048);
    events.push(usage_ev(session, 1, "test"));

    let first = runner_over(&root);
    for event in &events {
        first.store.append(event.clone()).await.expect("append");
    }
    first
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(first.cached_prefix()));
    let before = assembled(&events, &policy);
    first
        .store
        .append(usage_ev(session, 2, "test"))
        .await
        .expect("usage");
    first
        .store
        .append(block_decisions(session, "test"))
        .await
        .expect("block decisions");
    drop(first);

    let reopened = runner_over(&root);
    reopened.seed_session_from_log(session);
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(reopened.cached_prefix()));
    let after = assembled(&events, &policy);
    assert_eq!(
        before, after,
        "the resumed assembly serves the same folded bytes"
    );
    assert!(
        before.contains("\"folded\":true"),
        "the comparison covers the folded form"
    );
    remove_dir_all(&root).ok();
}

/// A model switch after a fold batch keeps the folds on resume: a payload's
/// folded form does not depend on the model that reads it.
#[tokio::test]
async fn test_fold_kept_on_switch() {
    let root = temp_dir().join(format!("fold-switch-{}-{}", id(), EventId::new()));
    create_dir_all(&root).expect("mkdir root");
    let session = SessionId::new();
    let mut events = aged_result(session, 24, 2_048);
    events.push(usage_ev(session, 1, "test"));
    let first = runner_over(&root);
    for event in &events {
        first.store.append(event.clone()).await.expect("append");
    }
    first
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(first.cached_prefix()));
    let before = assembled(&events, &policy);
    first
        .store
        .append(usage_ev(session, 2, "other"))
        .await
        .expect("usage");
    first
        .store
        .append(block_decisions(session, "other"))
        .await
        .expect("block decisions");
    drop(first);

    let reopened = runner_over(&root);
    reopened.seed_session_from_log(session);
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(reopened.cached_prefix()));
    assert_eq!(
        before,
        assembled(&events, &policy),
        "folds survive the model change"
    );
    remove_dir_all(&root).ok();
}

/// A provider turn with a live cache reading and a large input.
fn live_turn(input: u32) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: 100,
        cache_read_input_tokens: input - 1_000,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            cache_write_reported: false,
        },
        ..Usage::default()
    }
}

/// The number of fold records the log holds.
fn fold_records(runner: &Runner, session: SessionId) -> usize {
    runner
        .store()
        .trajectory_tail(session)
        .iter()
        .filter(|entry| matches!(entry.event, SessionEvent::PayloadFolds { .. }))
        .count()
}

/// A transcript whose first payload is huge and old, and whose second is
/// small and young: only the first is eligible until the second ages.
fn two_payloads(session: SessionId, later_rounds: usize) -> Vec<SessionLogEntry> {
    let mut events = vec![ev(session, SessionEvent::UserInput { text: "go".into() })];
    events.push(ev(
        session,
        SessionEvent::AssistantMessage {
            text: "big".into(),
            thinking: None,
        },
    ));
    events.push(ev(
        session,
        SessionEvent::ToolCall {
            call_id: "big".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "cargo test"}),
        },
    ));
    events.push(ev(
        session,
        SessionEvent::ToolResult {
            call_id: "big".into(),
            output: serde_json::json!({"stdout": "x".repeat(120_000)}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        },
    ));
    for round in 0..24 {
        events.push(ev(
            session,
            SessionEvent::AssistantMessage {
                text: format!("round {round}"),
                thinking: None,
            },
        ));
        if round == 9 {
            events.push(ev(
                session,
                SessionEvent::ToolCall {
                    call_id: "small".into(),
                    tool: "read".into(),
                    input: serde_json::json!({"path": "a.rs"}),
                },
            ));
            events.push(ev(
                session,
                SessionEvent::ToolResult {
                    call_id: "small".into(),
                    output: serde_json::json!({"stdout": "y".repeat(2_048)}),
                    duration_ms: 1,
                    started_at_ms: None,
                    diff: None,
                },
            ));
        }
    }
    for round in 0..later_rounds {
        events.push(ev(
            session,
            SessionEvent::AssistantMessage {
                text: format!("later {round}"),
                thinking: None,
            },
        ));
    }
    events
}

/// A payload once folded stops counting as reclaimable: under pressure with
/// a live cache, a batch that would only re-count the folded payload does not
/// run. Without the exclusion every turn above the threshold rewrote the
/// prefix.
#[tokio::test]
async fn test_fold_batch_not_repeated() {
    let runner = runner_on("test[1m]");
    let session = SessionId::new();
    let events = two_payloads(session, 0);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert_eq!(fold_records(&runner, session), 1);
    assert!(runner.cached_prefix().payload_folded("result:big"));
    assert!(
        !runner.cached_prefix().payload_folded("result:small"),
        "the young payload is not eligible yet"
    );

    // The provider reports a large, live-cached turn, so the next gate is
    // the pressure branch. The young payload reaches the age threshold.
    let usage = live_turn(120_000);
    record_turn(
        &runner.observability,
        "test",
        &usage,
        120_000,
        0,
        1_000_000,
        8_000,
    );
    // The prefix is live and was just used, so the collapse window is closed
    // and only the pressure branch can open a batch.
    runner.cached_prefix().record_turn(now_millis(), 119_000);
    let events = two_payloads(session, 15);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert_eq!(
        fold_records(&runner, session),
        1,
        "the folded payload is not re-counted as reclaimable"
    );
    assert!(
        !runner.cached_prefix().payload_folded("result:small"),
        "a few hundred saved bytes do not pay for a rewrite"
    );
}

/// The live-cache reclaim floor is the larger of a fixed minimum and a share
/// of the observed input, so a bigger request demands a bigger reclaim.
#[test]
fn test_live_floor_scales() {
    assert_eq!(
        super::live_reclaim_floor(120_000),
        80_000,
        "a small request uses the fixed floor"
    );
    assert_eq!(
        super::live_reclaim_floor(160_000),
        80_000,
        "a share at the floor keeps the floor"
    );
    assert_eq!(
        super::live_reclaim_floor(300_000),
        150_000,
        "a large request scales the floor to half of its input"
    );
}

/// Under a live cache, a batch that reclaims less than the request's share
/// of tokens waits for an open window: the rewrite would invalidate far more
/// cached suffix than it saves.
#[tokio::test]
async fn test_live_fold_defers() {
    let runner = runner_on("test[1m]");
    let session = SessionId::new();
    let events = two_payloads(session, 15);
    let usage = live_turn(200_000);
    record_turn(
        &runner.observability,
        "test",
        &usage,
        200_000,
        0,
        1_000_000,
        8_000,
    );
    runner.cached_prefix().record_turn(now_millis(), 199_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert_eq!(
        fold_records(&runner, session),
        0,
        "a small reclaim does not pay for the invalidated suffix"
    );
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "the aged payload waits for a window or a larger batch"
    );
}

/// Under a live cache, a batch that reclaims a share of the observed input
/// above the floor still runs in place.
#[tokio::test]
async fn test_live_fold_runs() {
    let runner = runner_on("test[1m]");
    let session = SessionId::new();
    let events = aged_result(session, 24, 500_000);
    let usage = live_turn(180_000);
    record_turn(
        &runner.observability,
        "test",
        &usage,
        180_000,
        0,
        1_000_000,
        8_000,
    );
    runner.cached_prefix().record_turn(now_millis(), 179_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert_eq!(fold_records(&runner, session), 1, "the large batch records");
    assert!(
        runner.cached_prefix().payload_folded("result:big"),
        "a reclaim above the live floor pays for the rewrite"
    );
}

/// A model switch changes the pressure band the live cache gate reads: a
/// previous 200k turn at 180k folds after the switch to a 1M model, and the
/// next usage record updates the fill denominator.
#[tokio::test]
async fn test_switched_model_updates_band() {
    let runner = runner_on("test");
    let session = SessionId::new();
    let events = aged_result(session, 24, 500_000);
    let usage = live_turn(180_000);
    record_turn(
        &runner.observability,
        "test",
        &usage,
        180_000,
        0,
        200_000,
        8_000,
    );
    runner.set_model("test[1m]".into());
    runner.cached_prefix().record_turn(now_millis(), 179_000);
    runner
        .plan_payload_folds(session, &events, "test[1m]")
        .await
        .expect("plan runs");
    assert_eq!(
        fold_records(&runner, session),
        1,
        "the new model's window lets the live batch fold"
    );
    record_turn(
        &runner.observability,
        "test[1m]",
        &usage,
        180_000,
        0,
        1_000_000,
        8_000,
    );
    let pct = runner
        .observability
        .lock()
        .expect("observability")
        .last_turn_delta()
        .and_then(|delta| delta.context_pct)
        .expect("fill known");
    assert!(
        (pct - 0.18).abs() < 1e-9,
        "the switched window is the fill denominator: {pct}"
    );
}

/// A live fold that would pay for itself skips when the request is close to
/// the force-compaction gate, leaving the prefix intact for compaction.
#[tokio::test]
async fn test_compaction_band_skips_fold() {
    let runner = runner_on("test[1m]");
    let session = SessionId::new();
    let events = aged_result(session, 24, 500_000);
    let usage = live_turn(250_000);
    record_turn(
        &runner.observability,
        "test",
        &usage,
        250_000,
        0,
        1_000_000,
        8_000,
    );
    runner.cached_prefix().record_turn(now_millis(), 249_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert_eq!(fold_records(&runner, session), 0);
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "a request in the compaction band avoids a live prefix rewrite"
    );
}

/// A fold clears the last provider-observed input: the shrunken view must
/// not be floored by the size the request had before the fold.
#[tokio::test]
async fn test_fold_clears_observed() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 24, 8_192);
    let usage = live_turn(230_000);
    record_turn(
        &runner.observability,
        "test",
        &usage,
        230_000,
        0,
        1_000_000,
        8_000,
    );
    assert!(
        runner
            .observability
            .lock()
            .expect("observability")
            .last_turn_delta()
            .is_some(),
        "the provider observation is recorded"
    );
    // A reported collapse opens the unconditional window.
    runner.cached_prefix().record_turn(1_000, 0);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        runner.cached_prefix().payload_folded("result:big"),
        "the fold ran"
    );
    assert!(
        runner
            .observability
            .lock()
            .expect("observability")
            .last_turn_delta()
            .is_none(),
        "the pre-fold observation no longer floors the estimate"
    );
}

/// A compaction folds old events out of the request but leaves them in the
/// log. The fold plan must see the selection, or every turn above the
/// pressure floor re-counts that old payload as reclaimable and rewrites
/// the prefix for no saving.
#[tokio::test]
async fn test_compacted_events_not_folded() {
    let runner = runner();
    let session = SessionId::new();
    let mut events = vec![ev(session, SessionEvent::UserInput { text: "go".into() })];
    let call = ev(
        session,
        SessionEvent::ToolCall {
            call_id: "old".into(),
            tool: "bash".into(),
            input: serde_json::json!({"command": "cargo test"}),
        },
    );
    let result = ev(
        session,
        SessionEvent::ToolResult {
            call_id: "old".into(),
            output: serde_json::json!({"stdout": "x".repeat(120_000)}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        },
    );
    let (call_id, result_id) = (call.id, result.id);
    events.push(call);
    events.push(result);
    for round in 0..24 {
        events.push(ev(
            session,
            SessionEvent::AssistantMessage {
                text: format!("round {round}"),
                thinking: None,
            },
        ));
    }
    let last_event = events.last().expect("events").id;
    let manifest = CheckpointManifest {
        id: CheckpointId::new(),
        session,
        last_event,
        summary: Some("old work folded".into()),
        plan: vec![TurnGroup {
            turn_id: call_id,
            disposition: Disposition::Summarized,
            event_ids: vec![call_id, result_id],
        }],
        ts: 0,
    };
    let snapshot = ContextSnapshot {
        session,
        events,
        last_checkpoint: Some(manifest.id),
        rewind_points: vec![manifest.id],
        manifest: Some(manifest),
    };
    // A live, recently used prefix with a large observed input: only the
    // pressure branch could open a batch.
    let usage = live_turn(120_000);
    record_turn(
        &runner.observability,
        "test",
        &usage,
        120_000,
        0,
        1_000_000,
        8_000,
    );
    runner.cached_prefix().record_turn(now_millis(), 119_000);
    let selected = runner
        .prepare_turn_events(session, &snapshot, "test")
        .await
        .expect("selection runs");
    assert!(
        !selected.iter().any(|event| event.id == result_id),
        "the summarized result is not in the request"
    );
    assert!(
        selected.iter().any(|event| matches!(
            &event.event,
            SessionEvent::UserInput { text } if text == "old work folded"
        )),
        "the summary stands in for it"
    );
    assert_eq!(
        fold_records(&runner, session),
        0,
        "an event the request no longer carries is not reclaimable"
    );
}

/// Only the user turn's first model call opens the economy band. The
/// per-call index resets on every model call, so a tool step deeper in the
/// turn must not read as the start; a length retry of the first call is not
/// a fresh start either.
#[test]
fn test_soft_needs_first_call() {
    let runner = runner();
    assert!(runner.at_user_turn_start(0), "no call spent yet");
    let _ = runner.advance_turn_budget();
    assert!(runner.at_user_turn_start(0), "the turn's first model call");
    let _ = runner.advance_turn_budget();
    assert!(
        !runner.at_user_turn_start(0),
        "a tool step mid-turn does not open the band"
    );
    runner.reset_user_turn();
    let _ = runner.advance_turn_budget();
    assert!(
        !runner.at_user_turn_start(1),
        "a length retry of the first call is mid-call, not a start"
    );
}

/// A folded form that the production runner serves is smaller than the
/// payload it replaces. This goes through runner.assemble_request, which
/// wires BudgetedRetentionPolicy(CacheLivenessRetentionPolicy), so it
/// catches a forwarding gap the unit tests that build the inner policy
/// directly would miss. The original content is also readable through
/// conversation_search by call_id, proving the fold loses nothing.
#[tokio::test]
async fn test_fold_through_budgeted_policy() {
    let runner = runner();
    // Verify the folding switch is wired through the runner to the state.
    runner.set_payload_folding(false);
    assert!(
        !runner.cached_prefix().folding_enabled(),
        "the runner forwards the switch"
    );
    runner.set_payload_folding(true);
    assert!(
        runner.cached_prefix().folding_enabled(),
        "and turns it back on"
    );
    let session = SessionId::new();
    let events = aged_result(session, 24, 8_192);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        runner.cached_prefix().payload_folded("result:big"),
        "the fold decision was recorded"
    );

    // Go through the full production stack: the runner wired
    // BudgetedRetentionPolicy wrapping CacheLivenessRetentionPolicy. If the
    // wrapper does not forward payload_folded, the assembly serves the raw
    // payload and the request never shrinks.
    let inference = runner.snapshot_inference();
    let (_, assembled) = runner.assemble_request(inference, &events, None, false);
    let folded = assembled
        .messages
        .iter()
        .find_map(|item| match item {
            InputItem::ToolResult { call_id, output } if call_id == "big" => Some(output),
            _ => None,
        })
        .expect("the result reaches the request");
    assert_eq!(
        folded["folded"], true,
        "the budgeted wrapper served the folded form"
    );
    let folded_len = serde_json::to_string(folded).expect("serialize").len();
    let orig_len = serde_json::to_string(&serde_json::json!({"stdout": "x".repeat(8_192)}))
        .expect("serialize")
        .len();
    assert!(
        folded_len < orig_len,
        "the folded form ({folded_len}) is smaller than the payload ({orig_len})"
    );

    // The original content is readable through conversation_search by call_id,
    // proving the fold loses nothing. The events must be in the store for the
    // search to walk them.
    let store = runner.store();
    for event in &events {
        store.append(event.clone()).await.expect("seed store");
    }
    let meter = Arc::new(AtomicU32::new(0));
    let search = ConversationSearchTool::new(Arc::clone(&store), Arc::clone(&meter));
    let ctx = ToolCtx::new("recall_1").with_session(session);
    let result = search
        .execute(ctx, serde_json::json!({"call_id": "big"}))
        .await
        .expect("recall answers");
    let result_str = result["result"].to_string();
    let text = result["result"]["text"].as_str().unwrap_or(&result_str);
    assert!(
        text.contains("x"),
        "the original output is readable: {text}"
    );
    assert!(
        meter.load(Ordering::Relaxed) >= 1,
        "the recall meter counted the folded read"
    );
}

/// A folded form is always smaller than the payload it replaces, even for
/// the smallest result that qualifies. Without the edge fix, a result under
/// twice the edge chars duplicated its full text in both head and tail and
/// the folded form grew larger than the original.
#[tokio::test]
async fn test_fold_form_never_grows() {
    let runner = runner();
    let session = SessionId::new();
    let events = aged_result(session, 24, 800);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    let policy = CacheLivenessRetentionPolicy::new(Arc::clone(runner.cached_prefix()));
    let items = assemble_model_input_with(
        &events,
        None,
        &policy,
        AssemblyScope {
            id: 1,
            mutating: true,
        },
    );
    let folded = items
        .iter()
        .find_map(|item| match item {
            InputItem::ToolResult { call_id, output } if call_id == "big" => Some(output),
            _ => None,
        })
        .expect("the result reaches the request");
    let folded_len = serde_json::to_string(folded).expect("serialize").len();
    let orig_len = serde_json::to_string(&serde_json::json!({"stdout": "x".repeat(800)}))
        .expect("serialize")
        .len();
    assert!(
        folded_len < orig_len,
        "the folded form ({folded_len}) is smaller than the payload ({orig_len})"
    );
}

/// An emergency fold takes the largest oversized inline payload remaining in
/// the request, one item at a time, and stops when none is left.
#[tokio::test]
async fn test_oversized_payload_folds_largest() {
    let runner = runner();
    let session = SessionId::new();
    let events = vec![
        ev(session, SessionEvent::UserInput { text: "go".into() }),
        ev(
            session,
            SessionEvent::ToolCall {
                call_id: "bigcall".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "x".repeat(40_000)}),
            },
        ),
        ev(
            session,
            SessionEvent::ToolResult {
                call_id: "bigcall".into(),
                output: serde_json::json!({"stdout": "y".repeat(50_000)}),
                duration_ms: 1,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    assert_eq!(
        runner
            .fold_oversized_tail(session, &events, "test")
            .await
            .expect("first fold runs"),
        1,
        "the largest payload folds first"
    );
    assert!(
        runner.cached_prefix().payload_folded("result:bigcall"),
        "the result key is held"
    );
    assert!(
        !runner.cached_prefix().payload_folded("args:bigcall"),
        "the smaller argument payload waits"
    );
    assert_eq!(
        runner
            .fold_oversized_tail(session, &events, "test")
            .await
            .expect("second fold runs"),
        1,
        "the next oversized payload folds on the next pass"
    );
    assert!(
        runner.cached_prefix().payload_folded("args:bigcall"),
        "the argument key is held"
    );
    assert_eq!(
        runner
            .fold_oversized_tail(session, &events, "test")
            .await
            .expect("third fold runs"),
        0,
        "nothing oversized and unfolded remains"
    );
    assert_eq!(
        fold_records(&runner, session),
        2,
        "each emergency fold writes one decision record"
    );
}

/// A payload whose folded form is not smaller is skipped, and the control
/// switch disables emergency folding.
#[tokio::test]
async fn test_oversized_fold_skips() {
    let enabled = runner();
    let session = SessionId::new();
    let mut fields = Map::new();
    for index in 0..2_000 {
        fields.insert(format!("field_{index}"), serde_json::json!("short value"));
    }
    let input = Value::Object(fields);
    assert!(serde_json::to_string(&input).expect("serialize").len() >= 32_768);
    let events = vec![
        ev(
            session,
            SessionEvent::UserInput {
                text: "x".repeat(40_000),
            },
        ),
        ev(
            session,
            SessionEvent::ToolCall {
                call_id: "wide".into(),
                tool: "edit".into(),
                input,
            },
        ),
    ];
    assert_eq!(
        enabled
            .fold_oversized_tail(session, &events, "test")
            .await
            .expect("fold runs"),
        1,
        "the foldable user input wins over the non-shrinking tool arguments"
    );
    assert!(
        enabled
            .cached_prefix()
            .payload_folded(&format!("user:{}", events[0].id)),
        "the user input is folded"
    );
    assert!(
        !enabled.cached_prefix().payload_folded("args:wide"),
        "non-shrinking arguments are never folded"
    );
    let disabled = runner();
    disabled.cached_prefix().set_folding_enabled(false);
    assert_eq!(
        disabled
            .fold_oversized_tail(session, &events, "test")
            .await
            .expect("disabled fold returns"),
        0,
        "folding disabled refuses the emergency path"
    );
}

/// A payload whose folded form would grow larger than the original is never
/// folded. Multi-byte text under the edge window makes the full-text head
/// heavier than the payload, so the hard invariant skips it.
#[tokio::test]
async fn test_fold_skips_growing_form() {
    let runner = runner();
    let session = SessionId::new();
    // 256 CJK chars = 768 bytes: above the result minimum, but the folded
    // form's head carries the full text (under 300 chars), so its serialized
    // form exceeds the payload.
    let cjk = "你".repeat(256);
    let mut events = vec![
        ev(session, SessionEvent::UserInput { text: "go".into() }),
        ev(
            session,
            SessionEvent::AssistantMessage {
                text: "start".into(),
                thinking: None,
            },
        ),
        ev(
            session,
            SessionEvent::ToolCall {
                call_id: "big".into(),
                tool: "bash".into(),
                input: serde_json::json!({"command": "cat"}),
            },
        ),
        ev(
            session,
            SessionEvent::ToolResult {
                call_id: "big".into(),
                output: serde_json::json!({"stdout": cjk}),
                duration_ms: 1,
                started_at_ms: None,
                diff: None,
            },
        ),
    ];
    for round in 0..24 {
        events.push(ev(
            session,
            SessionEvent::AssistantMessage {
                text: format!("round {round}"),
                thinking: None,
            },
        ));
    }
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "a folded form that grows the request is never folded"
    );
}
