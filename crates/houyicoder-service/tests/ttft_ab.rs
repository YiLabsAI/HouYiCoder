//! Live A/B: unfolded vs folded context, same endpoint and model.

use std::collections::HashMap;
use std::env::{temp_dir, var};
use std::fs::{create_dir_all, remove_dir_all};
use std::process::id;
use std::sync::Arc;

use houyicoder_api::provider::ModelProvider;
use houyicoder_api::session::SessionLog;
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_core::agent::Runner;
use houyicoder_service::composition::{BuildRunnerOptions, ProviderResolution};
use houyicoder_service::composition::{build_runner, resolve_provider};

const UNFOLDED_ROUNDS: usize = 19;
const UNFOLDED_RESULT_LEN: usize = 50_000;
const FOLDED_ROUNDS: usize = 160;
const FOLDED_RESULT_LEN: usize = 4_000;
const WARMUP: u32 = 1;
const MEASURED: u32 = 5;

fn ev(session: SessionId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

async fn seed(store: &Arc<dyn SessionLog>, session: SessionId, rounds: usize, result_len: usize) {
    let payload = "x".repeat(result_len);
    store
        .append(ev(
            session,
            SessionEvent::UserInput {
                text: "start".into(),
            },
        ))
        .await
        .expect("seed");
    for round in 0..rounds {
        let call = format!("c{round}");
        store
            .append(ev(
                session,
                SessionEvent::AssistantMessage {
                    text: format!("round {round}"),
                    thinking: None,
                },
            ))
            .await
            .expect("seed");
        store
            .append(ev(
                session,
                SessionEvent::ToolCall {
                    call_id: call.clone(),
                    tool: "bash".into(),
                    input: serde_json::json!({"command": format!("cat f{round}")}),
                },
            ))
            .await
            .expect("seed");
        store
            .append(ev(
                session,
                SessionEvent::ToolResult {
                    call_id: call,
                    output: serde_json::json!({"stdout": payload.clone()}),
                    duration_ms: 1,
                },
            ))
            .await
            .expect("seed");
    }
}

struct Row {
    turn: u32,
    prepare_ms: Option<u64>,
    headers_ms: Option<u64>,
    request_bytes: Option<u64>,
    input_tokens: u64,
    cache_read: u64,
}

type TimingTriple = (Option<u64>, Option<u64>, Option<u64>);

fn read_rows(runner: &Runner, session: SessionId) -> Vec<Row> {
    let entries = runner.store().trajectory_tail(session);
    let mut timings: HashMap<u32, TimingTriple> = HashMap::new();
    let mut usages: HashMap<u32, (u64, u64)> = HashMap::new();
    for entry in &entries {
        match &entry.event {
            SessionEvent::ModelStepTiming {
                turn,
                prepare_ms,
                headers_ms,
                request_bytes,
                ..
            } => {
                let slot = timings.entry(*turn).or_insert((None, None, None));
                if slot.0.is_none() {
                    slot.0 = *prepare_ms;
                }
                if slot.1.is_none() {
                    slot.1 = *headers_ms;
                }
                if slot.2.is_none() {
                    slot.2 = *request_bytes;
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
    let mut rows: Vec<Row> = timings
        .keys()
        .filter_map(|turn| {
            let (prep, hdr, bytes) = timings.get(turn)?;
            let (input, cache) = usages.get(turn).copied()?;
            Some(Row {
                turn: *turn,
                prepare_ms: *prep,
                headers_ms: *hdr,
                request_bytes: *bytes,
                input_tokens: input,
                cache_read: cache,
            })
        })
        .collect();
    rows.sort_by_key(|r| r.turn);
    rows
}

fn median(vals: &mut [u64]) -> u64 {
    if vals.is_empty() {
        return 0;
    }
    vals.sort();
    vals[vals.len() / 2]
}

fn med_u64(vals: Vec<u64>) -> u64 {
    let mut v = vals;
    median(&mut v)
}

fn print_table(label: &str, rows: &[Row]) {
    println!("\n=== {label} ===");
    println!(
        "{:>4}  {:>8}  {:>8}  {:>8}  {:>10}  {:>10}  {:>10}",
        "turn", "prep_ms", "hdr_ms", "ttft_ms", "req_bytes", "input_tok", "cache_read"
    );
    for row in rows {
        let ttft = row.prepare_ms.and_then(|p| row.headers_ms.map(|h| p + h));
        let req_kb = row.request_bytes.map(|b| b / 1024);
        println!(
            "{:>4}  {:>8?}  {:>8?}  {:>8?}  {:>10?}  {:>10}  {:>10}",
            row.turn,
            row.prepare_ms,
            row.headers_ms,
            ttft,
            req_kb,
            row.input_tokens,
            row.cache_read,
        );
    }
    let mut measured: Vec<&Row> = rows.iter().skip(WARMUP as usize).collect();
    if measured.is_empty() {
        return;
    }
    let prep = med_u64(measured.iter().filter_map(|r| r.prepare_ms).collect());
    let hdr = med_u64(measured.iter().filter_map(|r| r.headers_ms).collect());
    let ttft = med_u64(
        measured
            .iter()
            .filter_map(|r| r.prepare_ms.and_then(|p| r.headers_ms.map(|h| p + h)))
            .collect(),
    );
    let req = med_u64(measured.iter().filter_map(|r| r.request_bytes).collect());
    let input = med_u64(measured.iter().map(|r| r.input_tokens).collect());
    let cache = med_u64(measured.iter().map(|r| r.cache_read).collect());
    println!(
        "\n  median: prep {} ms, hdr {} ms, ttft {} ms, req {} KB, input {} tok, cache {} tok",
        prep,
        hdr,
        ttft,
        req / 1024,
        input,
        cache,
    );
    let _ = &mut measured;
}

#[tokio::test]
#[ignore = "spends real tokens against the configured endpoint"]
async fn test_ttft_folded_vs_unfolded() {
    let project = temp_dir().join(format!("ttft-ab-{}", id()));
    create_dir_all(&project).expect("mkdir");
    let resolved = resolve_provider(Some(project.to_str().unwrap()));
    let mut options = BuildRunnerOptions::default();
    options.project = Some(project.to_str().unwrap().to_string());
    options.home = Some(project.join("home"));
    options.no_sandbox = true;
    options.provider = Some(ProviderResolution {
        provider: Arc::clone(&resolved.provider) as Arc<dyn ModelProvider>,
        facts: resolved.facts,
        warnings: resolved.warnings,
    });
    let assembled = build_runner(options);
    let runner = &assembled.runner;
    if let Ok(model) = var("HOUYI_BENCH_MODEL")
        && !model.is_empty()
    {
        runner.set_model(model.clone());
    }
    runner.set_auto_memory(false);
    runner.set_auto_dream(false);

    // A: unfolded — 19 rounds of large results, age under the fold threshold.
    let session_a = SessionId::new();
    let store = runner.store();
    seed(&store, session_a, UNFOLDED_ROUNDS, UNFOLDED_RESULT_LEN).await;
    for turn in 0..WARMUP + MEASURED {
        runner
            .run(session_a, format!("Reply with just: turn {turn}"))
            .await
            .expect("run");
    }
    let rows_a = read_rows(runner, session_a);
    print_table("A: unfolded (~220k tokens, no fold)", &rows_a);

    // B: folded — 160 rounds, age past the threshold, folding triggers.
    let session_b = SessionId::new();
    let store = runner.store();
    seed(&store, session_b, FOLDED_ROUNDS, FOLDED_RESULT_LEN).await;
    for turn in 0..WARMUP + MEASURED {
        runner
            .run(session_b, format!("Reply with just: turn {turn}"))
            .await
            .expect("run");
    }
    let rows_b = read_rows(runner, session_b);
    print_table("B: folded (~220k compressed after fold)", &rows_b);

    // The headers_ms gap tells whether upload time scales with body size.
    let mut hdr_a: Vec<u64> = rows_a
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.headers_ms)
        .collect();
    let mut hdr_b: Vec<u64> = rows_b
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.headers_ms)
        .collect();
    if !hdr_a.is_empty() && !hdr_b.is_empty() {
        let med_a = median(&mut hdr_a);
        let med_b = median(&mut hdr_b);
        let gap = med_a.saturating_sub(med_b);
        println!(
            "\nheaders_ms median gap: A {} ms vs B {} ms (Δ {} ms). {}",
            med_a,
            med_b,
            gap,
            if gap > 200 {
                "Upload scales with body size — request gzip is worth adding."
            } else {
                "Upload is not the bottleneck — gzip would not help."
            }
        );
    }

    remove_dir_all(&project).ok();
}
