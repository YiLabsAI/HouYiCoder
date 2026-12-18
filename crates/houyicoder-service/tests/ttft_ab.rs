//! Live A/B TTFT comparison unfolded vs folded context.

use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all};
use std::process::id;

#[path = "common/bench_fixtures.rs"]
mod bench_fixtures;

use bench_fixtures::{
    WARMUP, ev, measurement_runner, med_ms, med_request, print_table, read_timings, run_turns,
};
use houyicoder_api::session::SessionLog;
use houyicoder_context::{SessionEvent, SessionId};

/// Rounds of realistic code-like tool output, each ~4 KB. 170 rounds of
/// 4 KB is ~680 KB, roughly 170-190k real tokens (diverse text, not
/// repeated chars that compress 8:1 under BPE). Kept under 220k so the
/// unfolded group does not trip the lossy compression gate.
const ROUNDS: usize = 170;
const LINES_PER_ROUND: usize = 55;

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

async fn seed(store: &dyn SessionLog, session: SessionId, marker: &str) {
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
                    started_at_ms: None,
                    diff: None,
                },
            ))
            .await
            .expect("seed");
    }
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
    let runner_unfolded = measurement_runner(project_unfolded.to_str().unwrap());
    runner_unfolded.set_payload_folding(false);
    let session_unfolded = SessionId::new();
    let store_unfolded = runner_unfolded.store();
    seed(&*store_unfolded, session_unfolded, "start-unfolded").await;
    run_turns(&runner_unfolded, session_unfolded).await;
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
    let runner_folded = measurement_runner(project_folded.to_str().unwrap());
    let session_folded = SessionId::new();
    let store_folded = runner_folded.store();
    seed(&*store_folded, session_folded, "start-folded").await;
    run_turns(&runner_folded, session_folded).await;
    assert!(
        runner_folded.cached_prefix().payload_folded("result:c0"),
        "the folded group folded the oldest payload"
    );
    let rows_folded = read_timings(&runner_folded, session_folded);
    print_table("Folded (compressed after fold)", &rows_folded);

    // Hard assertion. The folded request must be substantially smaller.
    let req_unfolded = med_request(&rows_unfolded);
    let req_folded = med_request(&rows_folded);
    assert!(
        req_folded * 2 < req_unfolded,
        "the folded request ({req_folded} bytes) is under half the unfolded ({req_unfolded} bytes)"
    );

    // The headers_ms gap tells whether upload time scales with body size.
    let med_unfolded = med_ms(&rows_unfolded, |r| r.headers_ms);
    let med_folded = med_ms(&rows_folded, |r| r.headers_ms);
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
    let _ = WARMUP;

    remove_dir_all(&base).ok();
}
