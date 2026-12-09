//! Live A/B TTFT comparison unfolded vs folded context.

use std::collections::HashMap;
use std::env::{temp_dir, var};
use std::fs::{create_dir_all, remove_dir_all};
use std::path::Path;
use std::process::id;
use std::sync::Arc;

use houyicoder_api::provider::ModelProvider;
use houyicoder_api::session::SessionLog;
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_core::agent::Runner;
use houyicoder_service::composition::{BuildRunnerOptions, ProviderResolution};
use houyicoder_service::composition::{build_runner, resolve_provider};

/// Rounds of realistic code-like tool output, each ~4 KB. 170 rounds of
/// 4 KB is ~680 KB, roughly 170-190k real tokens (diverse text, not
/// repeated chars that compress 8:1 under BPE). Kept under 220k so the
/// unfolded group does not trip the lossy compression gate.
const ROUNDS: usize = 170;
const LINES_PER_ROUND: usize = 55;
const WARMUP: u32 = 1;
const MEASURED: u32 = 5;

fn code_line(round: usize, line: usize) -> String {
    let verbs = ["Reading", "Parsing", "Checking", "Building", "Linking"];
    let files = [
        "src/main.rs",
        "lib/core.rs",
        "tests/integration.rs",
        "Cargo.toml",
    ];
    let verb = verbs[line % verbs.len()];
    let file = files[line % files.len()];
    format!(
        "{verb} {file}:{round}:{line} -- found {} chars, {} tokens\n",
        100 + line * 7,
        25 + line * 2
    )
}

fn tool_output(round: usize) -> String {
    let mut out = String::new();
    for line in 0..LINES_PER_ROUND {
        out.push_str(&code_line(round, line));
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

async fn seed(store: &Arc<dyn SessionLog>, session: SessionId, marker: &str) {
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
        let output = tool_output(round);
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
                    input: serde_json::json!({"command": format!("cargo check {round}")}),
                },
            ))
            .await
            .expect("seed");
        store
            .append(ev(
                session,
                SessionEvent::ToolResult {
                    call_id: call,
                    output: serde_json::json!({"stdout": output}),
                    duration_ms: 1,
                },
            ))
            .await
            .expect("seed");
    }
}

fn build_measurement_runner(project: &str) -> Runner {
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
async fn test_ttft_folded_vs_unfolded() {
    let base = temp_dir().join(format!("ttft-ab-{}", id()));
    create_dir_all(&base).expect("mkdir");

    // Unfolded control group. Folding is disabled so the request carries
    // the full ~170-190k token history. A distinct user-input marker
    // prevents the endpoint from cross-reading the other group's cache.
    let project_unfolded = base.join("unfolded");
    create_dir_all(&project_unfolded).expect("mkdir");
    let runner_unfolded = build_measurement_runner(project_unfolded.to_str().unwrap());
    runner_unfolded.set_payload_folding(false);
    let session_unfolded = SessionId::new();
    let store_unfolded = runner_unfolded.store();
    seed(&store_unfolded, session_unfolded, "start-unfolded").await;
    for turn in 0..WARMUP + MEASURED {
        runner_unfolded
            .run(session_unfolded, format!("Reply with just: turn {turn}"))
            .await
            .expect("run");
    }
    assert!(
        !runner_unfolded.cached_prefix().payload_folded("result:c0"),
        "the unfolded group never folds"
    );
    let rows_unfolded = read_timings(&runner_unfolded, session_unfolded);
    print_table("Unfolded (~170-190k tokens, folding off)", &rows_unfolded);

    // Folded group. Folding is enabled (the default). The first turn opens
    // the fold window (cache is cold) and compresses the 150 eligible
    // payloads, shrinking the request. A distinct marker prevents cache
    // cross-read.
    let project_folded = base.join("folded");
    create_dir_all(&project_folded).expect("mkdir");
    let runner_folded = build_measurement_runner(project_folded.to_str().unwrap());
    let session_folded = SessionId::new();
    let store_folded = runner_folded.store();
    seed(&store_folded, session_folded, "start-folded").await;
    for turn in 0..WARMUP + MEASURED {
        runner_folded
            .run(session_folded, format!("Reply with just: turn {turn}"))
            .await
            .expect("run");
    }
    assert!(
        runner_folded.cached_prefix().payload_folded("result:c0"),
        "the folded group folded the oldest payload"
    );
    let rows_folded = read_timings(&runner_folded, session_folded);
    print_table("Folded (compressed after fold)", &rows_folded);

    // Hard assertion. The folded request must be substantially smaller.
    let req_unfolded = med(rows_unfolded
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.request_bytes)
        .collect());
    let req_folded = med(rows_folded
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.request_bytes)
        .collect());
    assert!(
        req_folded * 2 < req_unfolded,
        "the folded request ({req_folded} bytes) is under half the unfolded ({req_unfolded} bytes)"
    );

    // The headers_ms gap tells whether upload time scales with body size.
    let mut hdr_unfolded: Vec<u64> = rows_unfolded
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.headers_ms)
        .collect();
    let mut hdr_folded: Vec<u64> = rows_folded
        .iter()
        .skip(WARMUP as usize)
        .filter_map(|r| r.headers_ms)
        .collect();
    if !hdr_unfolded.is_empty() && !hdr_folded.is_empty() {
        let med_unfolded = median(&mut hdr_unfolded);
        let med_folded = median(&mut hdr_folded);
        let gap = med_unfolded.saturating_sub(med_folded);
        println!(
            "\nheaders_ms median gap: unfolded {} ms vs folded {} ms (Δ {} ms). {}",
            med_unfolded,
            med_folded,
            gap,
            if gap > 200 {
                "Upload scales with body size — request gzip is worth adding."
            } else {
                "Upload is not the bottleneck — gzip would not help."
            }
        );
    }

    remove_dir_all(&base).ok();
}
