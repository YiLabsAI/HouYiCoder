use std::sync::Arc;
use std::sync::atomic::Ordering;

use houyicoder_context::{SessionEvent, SessionId, SessionLogEntry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::llm::{ToolDef, Usage, UsageProvenance};
use houyicoder_session::SessionStore;

use super::now_millis;

use crate::agent::Runner;
use crate::agent::ToolRegistry;
use crate::agent::append::new_event;
use crate::agent::context::AssemblyInput;
use crate::agent::context::cache_liveness::CACHE_TTL_MS;
use crate::agent::runner_config::RunnerConfig;
use crate::provider::test_support::FakeProvider;

fn reported_usage(input_tokens: u32, cache_read_input_tokens: u32) -> Usage {
    Usage {
        input_tokens,
        cache_read_input_tokens,
        provenance: UsageProvenance {
            input_reported: true,
            cache_read_reported: true,
            ..UsageProvenance::default()
        },
        ..Usage::default()
    }
}

fn test_runner(store: Arc<SessionStore>) -> Runner {
    Runner::new(
        store,
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    )
}

fn break_causes(events: &[SessionLogEntry]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.event {
            SessionEvent::CacheBreak { cause, .. } => Some(cause.clone()),
            _ => None,
        })
        .collect()
}

/// Shrinking input that keeps min(prev, cur) cached must not emit a break.
#[tokio::test]
async fn test_shrink_keeps_cache() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    runner
        .append_turn_usage(session, "m", &reported_usage(70_000, 69_500), false, None)
        .await
        .expect("turn 1");
    runner
        .append_turn_usage(session, "m", &reported_usage(44_000, 43_000), false, None)
        .await
        .expect("turn 2");

    let events = store.replay(session).await.expect("replay");
    assert!(
        break_causes(&events).is_empty(),
        "shrinking input that keeps min(prev, cur) cached must not report a break"
    );
}

/// A secondary drop after a collapse emits a second break when cache_read
/// falls below min(prev_input, cur_input).
#[tokio::test]
async fn test_secondary_drop_breaks() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    runner
        .append_turn_usage(session, "m", &reported_usage(348_437, 347_776), false, None)
        .await
        .expect("warm turn");
    runner
        .append_turn_usage(session, "m", &reported_usage(349_958, 3_456), false, None)
        .await
        .expect("first collapse");

    runner.cached_prefix().mark_retention_demoted();
    runner
        .append_turn_usage(session, "m", &reported_usage(351_158, 73_856), false, None)
        .await
        .expect("secondary demotion break");

    let events = store.replay(session).await.expect("replay");
    assert_eq!(
        break_causes(&events),
        vec!["unknown".to_string(), "retention-demoted".to_string()]
    );
}

/// The durable break carries the figures the detector compared, so a reader
/// needs no adjacent usage row to explain the shortfall.
#[tokio::test]
async fn test_break_records_metrics() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    runner
        .append_turn_usage(session, "m", &reported_usage(348_437, 347_776), false, None)
        .await
        .expect("warm turn");
    runner
        .append_turn_usage(session, "m", &reported_usage(349_958, 3_456), false, None)
        .await
        .expect("collapse");

    let events = store.replay(session).await.expect("replay");
    let Some(SessionEvent::CacheBreak {
        prev_input_tokens,
        input_tokens,
        cache_read_tokens,
        shortfall_tokens,
        idle_ms,
        folded_payloads,
        ..
    }) = events
        .iter()
        .map(|e| &e.event)
        .find(|event| matches!(event, SessionEvent::CacheBreak { .. }))
    else {
        panic!("the collapse records a break");
    };
    assert_eq!(*prev_input_tokens, Some(348_437));
    assert_eq!(*input_tokens, Some(349_958));
    assert_eq!(*cache_read_tokens, Some(3_456));
    assert_eq!(*shortfall_tokens, Some(348_437 - 3_456));
    assert_eq!(*idle_ms, None, "an unknown cause names no idle gap");
    assert_eq!(*folded_payloads, None, "no payload folded this turn");
}

/// A session that never observed a cache hit emits no break on zero reads,
/// even when an explicit attribution flag fires between turns.
#[tokio::test]
async fn test_never_hit_silent() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    runner
        .append_turn_usage(session, "m", &reported_usage(10_000, 0), false, None)
        .await
        .expect("append");
    runner
        .cache_model_switch_flag
        .store(true, Ordering::Relaxed);
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 0), false, None)
        .await
        .expect("append");
    runner
        .append_turn_usage(session, "m", &reported_usage(30_000, 0), false, None)
        .await
        .expect("append");

    let events = store.replay(session).await.expect("replay");
    assert!(
        break_causes(&events).is_empty(),
        "a session that never hit the cache must not emit breaks"
    );
}

/// Consecutive zero reads suppress repeated unknown breaks while keeping a
/// genuine second TTL expiry visible.
#[tokio::test]
async fn test_zero_reads_dedupe() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    runner
        .append_turn_usage(session, "m", &reported_usage(40_000, 39_000), false, None)
        .await
        .expect("warm");
    runner
        .append_turn_usage(session, "m", &reported_usage(41_000, 0), false, None)
        .await
        .expect("first zero");
    // Second consecutive zero with no prefix change or TTL gap: suppress unknown.
    runner
        .append_turn_usage(session, "m", &reported_usage(42_000, 0), false, None)
        .await
        .expect("second zero immediate");

    // Genuine second TTL expiry past the window must still emit ttl-expired.
    drop(
        runner
            .context_builder
            .build_for_turn(&[], None, None, &AssemblyInput::default(), false),
    );
    let hash = runner.context_builder.prompt_hash().expect("prompt hash");
    if let Ok(mut slot) = runner.cache_prev_prefix.lock() {
        let old = now_millis().saturating_sub(CACHE_TTL_MS + 1_000);
        *slot = Some((hash, old));
    }
    runner
        .append_turn_usage(session, "m", &reported_usage(43_000, 0), false, None)
        .await
        .expect("third zero after ttl");

    let events = store.replay(session).await.expect("replay");
    assert_eq!(
        break_causes(&events),
        vec!["unknown".to_string(), "ttl-expired".to_string()]
    );
    let idle = events
        .iter()
        .find_map(|entry| match &entry.event {
            SessionEvent::CacheBreak { cause, idle_ms, .. } if cause == "ttl-expired" => {
                Some(*idle_ms)
            }
            _ => None,
        })
        .flatten();
    assert!(
        idle.is_some_and(|ms| ms >= CACHE_TTL_MS),
        "the expired break records the idle gap: {idle:?}"
    );
}

/// Both live /clear and seeding across ContextCleared reset the break baseline.
#[tokio::test]
async fn test_clear_resets_baseline() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    runner
        .append_turn_usage(session, "m", &reported_usage(50_000, 49_000), false, None)
        .await
        .expect("pre-clear");
    runner.before_clear(session).await;
    store
        .append(new_event(
            session,
            SessionEvent::ContextCleared { prior_turn: 1 },
        ))
        .await
        .expect("clear event");
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 0), false, None)
        .await
        .expect("post-clear cold start");

    let events = store.replay(session).await.expect("replay");
    assert!(
        break_causes(&events).is_empty(),
        "post-clear cold start must not report a break against pre-clear usage"
    );

    // Reopening at the ContextCleared tail also seeds a clean baseline.
    let reopened = test_runner(store);
    reopened.seed_session_from_log(session);
    reopened
        .append_turn_usage(session, "m", &reported_usage(22_000, 0), false, None)
        .await
        .expect("reopened cold turn");
    let events = reopened.store().replay(session).await.expect("replay");
    assert!(
        break_causes(&events).is_empty(),
        "seeded state after ContextCleared must not carry pre-clear hit history"
    );
}

/// Each system prompt section change attributes to its own section cause.
#[tokio::test]
async fn test_prompt_section_causes() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    let assemble = |rules: Option<&str>, idx: Option<&str>, mcp: Option<&str>| {
        runner.context_builder.build_for_turn(
            &[],
            None,
            None,
            &AssemblyInput {
                tool_defs: &[],
                active_rules: rules,
                memory_index: idx,
                announced_skills: &[],
                discovered_skills: &[],
                mcp_instructions: mcp,
            },
            false,
        );
    };

    assemble(Some("- [r1] rule one"), Some("- m1: note"), Some("mcp a"));
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 19_500), false, None)
        .await
        .unwrap();

    // Active rules changed.
    assemble(Some("- [r1] rule two"), Some("- m1: note"), Some("mcp a"));
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 3_400), false, None)
        .await
        .unwrap();

    // Memory index changed.
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 20_000), false, None)
        .await
        .unwrap();
    assemble(
        Some("- [r1] rule two"),
        Some("- m2: changed"),
        Some("mcp a"),
    );
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 4_000), false, None)
        .await
        .unwrap();

    // MCP instructions changed.
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 20_000), false, None)
        .await
        .unwrap();
    assemble(
        Some("- [r1] rule two"),
        Some("- m2: changed"),
        Some("mcp b"),
    );
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 8_000), false, None)
        .await
        .unwrap();

    // Date line changed.
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 20_000), false, None)
        .await
        .unwrap();
    runner
        .context_builder
        .set_epoch_start_ms(now_millis().saturating_add(2 * 86_400_000));
    runner.context_builder.reset_frozen_prompt();
    assemble(
        Some("- [r1] rule two"),
        Some("- m2: changed"),
        Some("mcp b"),
    );
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 10_000), false, None)
        .await
        .unwrap();

    let events = store.replay(session).await.expect("replay");
    assert_eq!(
        break_causes(&events),
        vec![
            "system-active-rules-changed".to_string(),
            "system-memory-index-changed".to_string(),
            "system-mcp-instructions-changed".to_string(),
            "system-date-changed".to_string(),
        ]
    );
}

#[tokio::test]
async fn test_payload_fold_break_attributed() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();

    runner
        .append_turn_usage(session, "m", &reported_usage(120_000, 118_000), false, None)
        .await
        .unwrap();

    runner.cached_prefix().hold_payload_fold("result:c0");
    runner
        .append_turn_usage(session, "m", &reported_usage(105_000, 48_000), false, None)
        .await
        .unwrap();

    // Populate cache_prev_prefix via build_for_turn so the in-process branch runs too.
    runner.context_builder.build_for_turn(
        &[],
        None,
        None,
        &AssemblyInput {
            tool_defs: &[],
            active_rules: None,
            memory_index: None,
            announced_skills: &[],
            discovered_skills: &[],
            mcp_instructions: None,
        },
        false,
    );
    runner
        .append_turn_usage(session, "m", &reported_usage(120_000, 118_000), false, None)
        .await
        .unwrap();

    runner.cached_prefix().hold_payload_fold("result:c1");
    runner
        .append_turn_usage(session, "m", &reported_usage(95_000, 42_000), false, None)
        .await
        .unwrap();

    // Flag is single-turn: a later unexplained shortfall still reports unknown.
    runner
        .append_turn_usage(session, "m", &reported_usage(96_000, 10_000), false, None)
        .await
        .unwrap();

    let events = store.replay(session).await.expect("replay");
    assert_eq!(
        break_causes(&events),
        vec![
            "payload-fold".to_string(),
            "payload-fold".to_string(),
            "unknown".to_string(),
        ]
    );
    let folded: Vec<Option<u32>> = events
        .iter()
        .filter_map(|e| match &e.event {
            SessionEvent::CacheBreak {
                folded_payloads, ..
            } => Some(*folded_payloads),
            _ => None,
        })
        .collect();
    assert_eq!(
        folded,
        vec![Some(1), Some(1), None],
        "each break records the payloads folded this turn"
    );
}

/// A reopened session compares its first request against the persisted
/// prefix fingerprint, so a tool-schema change is named instead of unknown.
#[tokio::test]
async fn test_resume_names_tools_change() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();
    let assemble = |runner: &Runner, tools: &[ToolDef]| {
        runner.context_builder.build_for_turn(
            &[],
            None,
            None,
            &AssemblyInput {
                tool_defs: tools,
                active_rules: None,
                memory_index: None,
                announced_skills: &[],
                discovered_skills: &[],
                mcp_instructions: None,
            },
            false,
        );
    };
    assemble(&runner, &[]);
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 19_500), false, None)
        .await
        .expect("first session hit");

    let reopened = test_runner(store.clone());
    reopened.seed_session_from_log(session);
    let tool = ToolDef {
        name: "extra_tool".into(),
        description: "desc".into(),
        input_schema: serde_json::json!({"type": "object"}),
    };
    assemble(&reopened, &[tool]);
    reopened
        .append_turn_usage(session, "m", &reported_usage(20_000, 3_000), false, None)
        .await
        .expect("reopened miss");

    let events = store.replay(session).await.expect("replay");
    assert_eq!(break_causes(&events), vec!["tools-changed".to_string()]);
}

/// A historical-reasoning strip names its own cache break cause.
#[tokio::test]
async fn test_reasoning_strip_break_cause() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = test_runner(store.clone());
    let session = SessionId::new();
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 19_500), false, None)
        .await
        .expect("first hit");
    runner.cached_prefix().mark_reasoning_stripped();
    runner
        .append_turn_usage(session, "m", &reported_usage(20_000, 3_000), false, None)
        .await
        .expect("strip miss");
    let events = store.replay(session).await.expect("replay");
    assert_eq!(
        break_causes(&events),
        vec!["turn-reasoning-strip".to_string()]
    );
}
