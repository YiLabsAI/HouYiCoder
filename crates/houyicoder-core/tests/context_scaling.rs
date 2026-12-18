//! Context assembly stays proportional to the history it walks, and a live
//! turn appends to the previous request without rewriting it.

use std::hint::black_box;
use std::time::{Duration, Instant};

use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_core::agent::assemble_model_input;

fn ev(session: SessionId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

/// A transcript of tool rounds: a user prompt, then for each round an
/// assistant message, a read call, and its small result.
fn transcript(rounds: usize) -> Vec<SessionLogEntry> {
    let session = SessionId::new();
    let mut events = vec![ev(
        session,
        SessionEvent::UserInput {
            text: "start".into(),
        },
    )];
    for round in 0..rounds {
        events.push(ev(
            session,
            SessionEvent::AssistantMessage {
                text: format!("round {round}"),
                thinking: None,
            },
        ));
        let call = format!("c{round}");
        events.push(ev(
            session,
            SessionEvent::ToolCall {
                call_id: call.clone(),
                tool: "read".into(),
                input: serde_json::json!({"path": format!("src/file{round}.rs")}),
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

/// The fastest of several assemblies, so a scheduling hiccup does not decide
/// the measurement.
fn fastest(events: &[SessionLogEntry]) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let started = Instant::now();
        let items = assemble_model_input(events, None);
        black_box(items);
        best = best.min(started.elapsed());
    }
    best
}

/// Three times the history must not cost near nine times the walk: the
/// per-result scans this replaced were quadratic in the transcript. The
/// bound also leaves room for a contended machine.
#[test]
fn test_assembly_cost_bounded() {
    let small = transcript(800);
    let large = transcript(2_400);
    black_box(assemble_model_input(&small, None));
    let small_ns = fastest(&small).as_nanos().max(1);
    let large_ns = fastest(&large).as_nanos().max(1);
    let ratio = large_ns as f64 / small_ns as f64;
    assert!(
        ratio < 6.0,
        "three times the history cost {ratio:.1} times the walk; assembly is superlinear"
    );
}

/// A live turn appends to the previous request: every item the earlier
/// assembly carried is still carried, unchanged, in the new one.
#[test]
fn test_new_turn_preserves_prefix() {
    let session = SessionId::new();
    let mut events = transcript(40);
    let before = assemble_model_input(&events, None);
    events.push(ev(
        session,
        SessionEvent::UserInput {
            text: "and then?".into(),
        },
    ));
    let after = assemble_model_input(&events, None);
    assert!(after.len() > before.len(), "the new turn adds items");
    assert_eq!(
        &after[..before.len()],
        &before[..],
        "the earlier request bytes are unchanged"
    );
}

/// Offline report of the assembly cost at several history sizes. Run with
/// --ignored --nocapture to print the measurements.
#[test]
#[ignore]
fn test_assembly_timings() {
    for rounds in [400, 800, 1_600, 3_200] {
        let events = transcript(rounds);
        let warm = assemble_model_input(&events, None);
        black_box(warm);
        let elapsed = fastest(&events);
        println!("{rounds} rounds ({} events): {elapsed:?}", events.len());
    }
}
