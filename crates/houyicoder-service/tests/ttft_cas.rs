//! Live A/B TTFT comparison inline vs CAS-isolated large tool outputs.
//!
//! Both groups seed the same 64 KB-per-round history. The inline group
//! writes raw results; the isolated group writes the field-level block_ref
//! marker the isolate stage produces and stores the full payload in the
//! shared block store, so the retention tiers serve markers. No product
//! code differs between the groups.

use std::collections::HashMap;
use std::env::{temp_dir, var};
use std::fs::{create_dir_all, remove_dir_all};
use std::path::Path;
use std::process::id;
use std::sync::Arc;

use houyicoder_api::provider::ModelProvider;
use houyicoder_api::session::SessionLog;
use houyicoder_context::{ContextBackend, EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_core::agent::Runner;
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::block_ref::{BLOCK_BYTES_KEY, BLOCK_REF_KEY, HINT_KEY, PREVIEW_KEY};
use houyicoder_service::composition::{BuildRunnerOptions, ProviderResolution};
use houyicoder_service::composition::{build_runner, resolve_provider};

/// Rounds of tool output, each ~64 KB — past the 32 KB isolate threshold.
/// Sixty rounds keeps both groups under the 220k lossy-compression gate.
const ROUNDS: usize = 60;
const CHARS_PER_ROUND: usize = 64_000;
const WARMUP: u32 = 1;
const MEASURED: u32 = 5;

fn big_output(round: usize) -> String {
    let verbs = ["Reading", "Parsing", "Checking", "Building", "Linking"];
    let mut out = String::new();
    let mut seed = round;
    let mut remaining = CHARS_PER_ROUND;
    let mut line = 0;
    while remaining > 0 {
        let verb = verbs[line % verbs.len()];
        seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
        let width = 40 + (seed % 80);
        let record = format!(
            "{verb} src/f{round}_{line}.rs -- width {width} tokens {}\n",
            seed % 9000
        );
        let take = record.len().min(remaining);
        out.push_str(&record[..take]);
        remaining -= take;
        line += 1;
    }
    out
}

fn ev(session: SessionId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: kind,
    }
}

async fn seed_rounds(
    store: &Arc<dyn SessionLog>,
    session: SessionId,
    marker: &str,
    backend: Option<&dyn ContextBackend>,
) {
    store
        .append(ev(
            session,
            SessionEvent::UserInput {
                text: marker.into(),
            },
        ))
        .await
        .expect("seed");
    for round in 0..ROUNDS {
        let call = format!("c{round}");
        let output = big_output(round);
        store
            .append(ev(
                session,
                SessionEvent::AssistantMessage {
                    text: format!("round {round} done"),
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
                    input: serde_json::json!({"command": format!("cat big_{round}.log")}),
                },
            ))
            .await
            .expect("seed");
        let result = match backend {
            // Isolated group: store the payload in the block store and write
            // the field-level marker the isolate stage produces.
            Some(backend) => {
                let hash = backend
                    .block_put(serde_json::to_vec(&output).expect("payload serializes"))
                    .await
                    .expect("block stored");
                serde_json::json!({
                    "stdout": {
                        BLOCK_REF_KEY: hash.0,
                        PREVIEW_KEY: &output[..output.len().min(200)],
                        BLOCK_BYTES_KEY: output.len(),
                        HINT_KEY: "large output compacted; search the conversation to read it",
                        "data_tag": false,
                    }
                })
            }
            // Inline group: the raw payload rides the event.
            None => serde_json::json!({"stdout": output}),
        };
        store
            .append(ev(
                session,
                SessionEvent::ToolResult {
                    call_id: call,
                    output: result,
                    duration_ms: 1,
                },
            ))
            .await
            .expect("seed");
    }
}

fn build_measurement_runner(project: &str, backend: InMemoryBackend) -> Runner {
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
    options.backend = Some(Box::new(backend));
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
    // Folding stays on for both groups: the same age-based folds apply, so
    // the only variable between the groups is the CAS isolation.
    runner
}

struct TimingRow {
    turn: u32,
    prepare_ms: Option<u64>,
    headers_ms: Option<u64>,
    ttft_ms: Option<u64>,
    request_bytes: Option<u64>,
    input_tokens: u64,
    cache_read: u64,
}

type TimingFields = (Option<u64>, Option<u64>, Option<u64>, Option<u64>);

fn read_timings(runner: &Runner, session: SessionId) -> Vec<TimingRow> {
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

fn median(vals: &mut [u64]) -> u64 {
    if vals.is_empty() {
        return 0;
    }
    vals.sort();
    vals[vals.len() / 2]
}

fn med(vals: Vec<u64>) -> u64 {
    let mut v = vals;
    median(&mut v)
}

fn print_table(label: &str, rows: &[TimingRow]) {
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
    let measured: Vec<&TimingRow> = rows.iter().skip(WARMUP as usize).collect();
    if measured.is_empty() {
        return;
    }
    let prep = med(measured.iter().filter_map(|r| r.prepare_ms).collect());
    let hdr = med(measured.iter().filter_map(|r| r.headers_ms).collect());
    let ttft = med(measured.iter().filter_map(|r| r.ttft_ms).collect());
    let req = med(measured.iter().filter_map(|r| r.request_bytes).collect());
    let input = med(measured.iter().map(|r| r.input_tokens).collect());
    let cache = med(measured.iter().map(|r| r.cache_read).collect());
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

#[tokio::test]
#[ignore = "spends real tokens against the configured endpoint"]
async fn test_ttft_cas_vs_inline() {
    let base = temp_dir().join(format!("ttft-cas-{}", id()));
    create_dir_all(&base).expect("mkdir");

    // Inline group. The raw 64 KB payload rides every event, so the request
    // carries the full history.
    let project_inline = base.join("inline");
    create_dir_all(&project_inline).expect("mkdir");
    let runner_inline =
        build_measurement_runner(project_inline.to_str().unwrap(), InMemoryBackend::new());
    let session_inline = SessionId::new();
    let store_inline = runner_inline.store();
    seed_rounds(&store_inline, session_inline, "start-cas-inline", None).await;
    for turn in 0..WARMUP + MEASURED {
        runner_inline
            .run(session_inline, format!("Reply with just: turn {turn}"))
            .await
            .expect("run");
    }
    let rows_inline = read_timings(&runner_inline, session_inline);
    print_table("Inline (64 KB results ride whole)", &rows_inline);

    // Isolated group. The runner owns the backend; seed reaches it through
    // the store so the blocks and the markers describe the same store.
    let project_isolated = base.join("isolated");
    create_dir_all(&project_isolated).expect("mkdir");
    let runner_isolated =
        build_measurement_runner(project_isolated.to_str().unwrap(), InMemoryBackend::new());
    let session_isolated = SessionId::new();
    let store_isolated = runner_isolated.store();
    let backend = store_isolated.backend();
    seed_rounds(
        &store_isolated,
        session_isolated,
        "start-cas-on",
        Some(backend),
    )
    .await;
    for turn in 0..WARMUP + MEASURED {
        runner_isolated
            .run(session_isolated, format!("Reply with just: turn {turn}"))
            .await
            .expect("run");
    }
    let rows_isolated = read_timings(&runner_isolated, session_isolated);
    print_table("Isolated (CAS externalized at seed)", &rows_isolated);

    // Hard assertion. The isolated request must be smaller than the inline.
    let req_inline = med(rows_inline
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.request_bytes)
        .collect());
    let req_isolated = med(rows_isolated
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.request_bytes)
        .collect());
    assert!(
        req_isolated < req_inline,
        "the isolated request ({req_isolated} bytes) is smaller than the inline ({req_inline} bytes)"
    );

    let mut hdr_inline: Vec<u64> = rows_inline
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.headers_ms)
        .collect();
    let mut hdr_isolated: Vec<u64> = rows_isolated
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.headers_ms)
        .collect();
    if !hdr_inline.is_empty() && !hdr_isolated.is_empty() {
        let med_inline = median(&mut hdr_inline);
        let med_isolated = median(&mut hdr_isolated);
        let gap = med_inline.saturating_sub(med_isolated);
        println!(
            "\nheaders_ms median gap: inline {} ms vs isolated {} ms (Δ {} ms).",
            med_inline, med_isolated, gap
        );
    }

    remove_dir_all(&base).ok();
}
