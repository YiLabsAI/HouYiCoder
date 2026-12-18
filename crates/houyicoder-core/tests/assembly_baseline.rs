//! Offline measurement of the per-result scans the retention index replaced.
//!
//! This file is a measurement baseline, not a gate: it prints the cost of the
//! old quadratic walk beside the indexed assembly at several history sizes.
//! Run with --ignored --nocapture.

use std::collections::HashSet;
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

/// Each result searched backward for its call and forward for its age and
/// any answering result: the walk the retention index replaced. The forward
/// scan stops at the first answered call, a simplified stand-in for the
/// resource-aware predicate, so the printed figure is a floor on the old
/// cost, not its exact constant.
fn legacy_scan(events: &[SessionLogEntry]) -> usize {
    let mut found = 0usize;
    for (i, entry) in events.iter().enumerate() {
        let SessionEvent::ToolResult { call_id, .. } = &entry.event else {
            continue;
        };
        let own = events[..i].iter().rev().find(
            |ev| matches!(&ev.event, SessionEvent::ToolCall { call_id: cid, .. } if cid == call_id),
        );
        if own.is_none() {
            continue;
        }
        let age = events[i + 1..]
            .iter()
            .filter(|ev| matches!(ev.event, SessionEvent::AssistantMessage { .. }))
            .count();
        let answered: HashSet<&str> = events[i + 1..]
            .iter()
            .filter_map(|ev| match &ev.event {
                SessionEvent::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        for ev in &events[i + 1..] {
            if let SessionEvent::ToolCall { call_id: later, .. } = &ev.event
                && answered.contains(later.as_str())
            {
                found += age;
                break;
            }
        }
    }
    found
}

fn fastest(events: &[SessionLogEntry]) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let started = Instant::now();
        black_box(assemble_model_input(events, None));
        best = best.min(started.elapsed());
    }
    best
}

/// Print both costs at four history sizes.
#[test]
#[ignore]
fn test_assembly_baseline() {
    for rounds in [400, 800, 1_600, 3_200] {
        let events = transcript(rounds);
        black_box(assemble_model_input(&events, None));
        let indexed = fastest(&events);
        let started = Instant::now();
        black_box(legacy_scan(&events));
        let legacy = started.elapsed();
        println!(
            "{rounds} rounds ({} events): indexed {indexed:?}, legacy scans {legacy:?}",
            events.len()
        );
    }
}
