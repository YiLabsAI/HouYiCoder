//! Fold planning: when a batch runs, what it records, and what the assembly
//! serves once the decision is held.

use std::sync::Arc;

use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::path::Path;
use std::process::id;

use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_memory::{InMemoryBackend, LocalFileBackend, SyncPolicy};
use houyicoder_protocol::llm::InputItem;
use houyicoder_session::SessionStore;

use crate::agent::context::cache_liveness::CacheLivenessRetentionPolicy;
use crate::agent::context::retention::{AssemblyScope, RetentionPolicy};
use crate::agent::context::turn_group::assemble_model_input_with;
use crate::agent::{Runner, ToolRegistry, runner_config::RunnerConfig};
use crate::provider::test_support::FakeProvider;

fn ev(session: SessionId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

fn runner() -> Arc<Runner> {
    Arc::new(Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("done")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            ..RunnerConfig::default()
        },
    ))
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
    let stub = items.iter().find_map(|item| match item {
        InputItem::ToolResult { call_id, output } if call_id == "big" => Some(output),
        _ => None,
    });
    let stub = stub.expect("the result still reaches the request");
    assert_eq!(stub["folded"], true, "the result is a stub: {stub}");
    assert!(
        stub["head"].as_str().is_some_and(|head| !head.is_empty()),
        "the head preview survives: {stub}"
    );
    let full = serde_json::to_string(&serde_json::json!({"stdout": "x".repeat(8_192)}))
        .expect("payload serializes")
        .len();
    let stub_len = serde_json::to_string(stub).expect("stub serializes").len();
    assert!(
        stub_len * 2 < full,
        "the stub is under half the payload: {stub_len} against {full}"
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
    runner
        .cached_prefix()
        .record_turn(super::now_millis(), 5_000);
    runner
        .plan_payload_folds(session, &events, "test")
        .await
        .expect("plan runs");
    assert!(
        !runner.cached_prefix().payload_folded("result:big"),
        "a live, recent prefix is left untouched"
    );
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
    assert_eq!(folded["folded"], true, "the arguments are a stub: {folded}");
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
