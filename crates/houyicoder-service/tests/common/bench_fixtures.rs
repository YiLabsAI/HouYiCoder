//! Shared measurement fixtures for the live TTFT benchmarks.
//!
//! The folded-context and the CAS-isolation benchmarks both drive a real
//! runner against the resolved endpoint, seed a session through the store,
//! and read the six timing columns from the durable events. The builders
//! and readers live here once, so the two experiments differ only in the
//! variable each measures.

use std::collections::HashMap;
use std::env::var;
use std::path::Path;
use std::sync::Arc;

use houyicoder_api::provider::ModelProvider;
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_core::agent::Runner;
use houyicoder_memory::InMemoryBackend;
use houyicoder_service::composition::BuildRunnerOptions;
use houyicoder_service::composition::ProviderResolution;
use houyicoder_service::composition::{build_runner, resolve_provider};

pub const WARMUP: u32 = 1;
pub const MEASURED: u32 = 5;

/// One durable log entry with a fresh id, so a test can spell a history
/// without rebuilding each field.
pub fn ev(session: SessionId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

/// A runner over its own workspace, assembled by the production root so
/// every request is built the way the product builds it, over the resolved
/// endpoint. Both memory gates are off so one turn is one endpoint call.
pub fn measurement_runner(project: &str) -> Runner {
    let resolved = resolve_provider(Some(project));
    let workspace = Path::new(project);
    let name = workspace
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut options = BuildRunnerOptions::default();
    options.project = Some(project.to_string());
    options.home = Some(workspace.with_file_name(format!("{name}-home")));
    options.no_sandbox = true;
    options.backend = Some(Box::new(InMemoryBackend::new()));
    options.provider = Some(ProviderResolution {
        provider: Arc::clone(&resolved.provider) as Arc<dyn ModelProvider>,
        facts: resolved.facts,
        warnings: resolved.warnings,
    });
    let assembled = build_runner(options);
    let runner = assembled.runner;
    if let Ok(model) = var("HOUYI_BENCH_MODEL")
        && !model.is_empty()
    {
        runner.set_model(model);
    }
    runner.set_auto_memory(false);
    runner.set_auto_dream(false);
    runner
}

/// One row of the timing table, from the durable events of one turn.
pub struct TimingRow {
    pub turn: u32,
    pub prepare_ms: Option<u64>,
    pub headers_ms: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub request_bytes: Option<u64>,
    pub input_tokens: u64,
    pub cache_read: u64,
}

type TimingFields = (Option<u64>, Option<u64>, Option<u64>, Option<u64>);

/// Read every turn's timing and usage from the session log, in turn order.
pub fn read_timings(runner: &Runner, session: SessionId) -> Vec<TimingRow> {
    let entries = runner.store().trajectory_tail(session);
    let mut timings: HashMap<u32, TimingFields> = HashMap::new();
    let mut usages: HashMap<u32, (u64, u64)> = HashMap::new();
    for entry in &entries {
        match &entry.event {
            SessionEvent::ModelStepTiming {
                turn,
                prepare_ms,
                headers_ms,
                request_bytes,
                ttft_ms,
                ..
            } => {
                let slot = timings.entry(*turn).or_insert((None, None, None, None));
                if slot.0.is_none() {
                    slot.0 = *prepare_ms;
                }
                if slot.1.is_none() {
                    slot.1 = *headers_ms;
                }
                if slot.2.is_none() {
                    slot.2 = *request_bytes;
                }
                if slot.3.is_none() {
                    slot.3 = *ttft_ms;
                }
            }
            SessionEvent::TurnUsage {
                turn,
                input_tokens,
                cache_read_input_tokens,
                ..
            } => {
                usages.insert(*turn, (*input_tokens, *cache_read_input_tokens));
            }
            _ => {}
        }
    }
    let mut rows: Vec<TimingRow> = timings
        .keys()
        .filter_map(|turn| {
            let (prep, hdr, bytes, ttft) = timings.get(turn)?;
            let (input, cache) = usages.get(turn).copied()?;
            Some(TimingRow {
                turn: *turn,
                prepare_ms: *prep,
                headers_ms: *hdr,
                ttft_ms: *ttft,
                request_bytes: *bytes,
                input_tokens: input,
                cache_read: cache,
            })
        })
        .collect();
    rows.sort_by_key(|r| r.turn);
    rows
}

/// The median of the measured turns of a request column, in bytes.
pub fn med_request(rows: &[TimingRow]) -> u64 {
    med(rows
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.request_bytes)
        .collect())
}

/// The median of the measured turns of a duration column, in milliseconds.
pub fn med_ms(rows: &[TimingRow], pick: fn(&TimingRow) -> Option<u64>) -> u64 {
    med(rows.iter().skip(WARMUP as usize).filter_map(pick).collect())
}

/// The median of the measured turns of a token column.
pub fn med_tokens(rows: &[TimingRow], pick: fn(&TimingRow) -> u64) -> u64 {
    med(rows.iter().skip(WARMUP as usize).map(pick).collect())
}

fn med(vals: Vec<u64>) -> u64 {
    let mut v = vals;
    if v.is_empty() {
        return 0;
    }
    v.sort();
    v[v.len() / 2]
}

/// Print the per-turn table and the measured medians.
pub fn print_table(label: &str, rows: &[TimingRow]) {
    println!("\n=== {label} ===");
    println!(
        "{:>4}  {:>8}  {:>8}  {:>8}  {:>10}  {:>10}  {:>10}",
        "turn", "prep_ms", "hdr_ms", "ttft_ms", "req_KB", "input_tok", "cache_read"
    );
    for row in rows {
        let req_kb = row.request_bytes.map(|b| b / 1024);
        println!(
            "{:>4}  {:>8?}  {:>8?}  {:>8?}  {:>10?}  {:>10}  {:>10}",
            row.turn,
            row.prepare_ms,
            row.headers_ms,
            row.ttft_ms,
            req_kb,
            row.input_tokens,
            row.cache_read,
        );
    }
    let prep = med_ms(rows, |r| r.prepare_ms);
    let hdr = med_ms(rows, |r| r.headers_ms);
    let ttft = med_ms(rows, |r| r.ttft_ms);
    let req = med_request(rows);
    let input = med_tokens(rows, |r| r.input_tokens);
    let cache = med_tokens(rows, |r| r.cache_read);
    println!(
        "\n  median: prep {} ms, hdr {} ms, ttft {} ms, req {} KB, input {} tok, cache {} tok",
        prep,
        hdr,
        ttft,
        req / 1024,
        input,
        cache,
    );
}

/// Drive the session for the warmup plus measured turns, answering each
/// prompt with a short reply.
pub async fn run_turns(runner: &Runner, session: SessionId) {
    for turn in 0..WARMUP + MEASURED {
        runner
            .run(session, format!("Reply with just: turn {turn}"))
            .await
            .expect("run");
    }
}
