//! Live A/B TTFT comparison inline vs CAS-isolated large tool outputs.

use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all};
use std::process::id;

#[path = "common/bench_fixtures.rs"]
mod bench_fixtures;

use bench_fixtures::{
    ev, measurement_runner, med_ms, med_request, print_table, read_timings, run_turns,
};
use houyicoder_api::session::SessionLog;
use houyicoder_context::{ContextBackend, SessionEvent, SessionId};
use houyicoder_protocol::block_ref::{BLOCK_BYTES_KEY, BLOCK_REF_KEY, HINT_KEY, PREVIEW_KEY};

/// Rounds of tool output, each ~64 KB — past the 32 KB isolate threshold.
/// Nine rounds keeps the total under the lossy-compression gate and every
/// round under the fold engine's protected window, so the only variable
/// between the groups is the CAS isolation.
const ROUNDS: usize = 9;
const CHARS_PER_ROUND: usize = 64_000;

fn large_output(round: usize) -> String {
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

/// The first 200 characters of a payload, the preview the isolate stage
/// stores in the marker. Character-based, the way the production path
/// builds it.
fn preview_chars(output: &str) -> String {
    output.chars().take(200).collect()
}

async fn seed_rounds(
    store: &dyn SessionLog,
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
        let output = large_output(round);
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
                    input: serde_json::json!({"command": format!("cat large_{round}.log")}),
                },
            ))
            .await
            .expect("seed");
        let result = match backend {
            // Isolated group: the payload is stored in the block store and
            // the event carries the field-level marker.
            Some(backend) => {
                let hash = backend
                    .block_put(serde_json::to_vec(&output).expect("payload serializes"))
                    .await
                    .expect("block stored");
                serde_json::json!({
                    "stdout": {
                        BLOCK_REF_KEY: hash.0,
                        PREVIEW_KEY: preview_chars(&output),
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
                    started_at_ms: None,
                    diff: None,
                },
            ))
            .await
            .expect("seed");
    }
}

/// Count boundary events the experiment must not produce. A compaction or a
/// fold record would mean the group measured something other than the
/// variable under test.
fn boundary_events(store: &dyn SessionLog, session: SessionId) -> usize {
    store
        .trajectory_tail(session)
        .iter()
        .filter(|entry| {
            matches!(
                entry.event,
                SessionEvent::CompactionBoundary { .. } | SessionEvent::PayloadFolds { .. }
            )
        })
        .count()
}

#[tokio::test]
#[ignore = "spends real tokens against the configured endpoint"]
async fn test_ttft_cas_vs_inline() {
    let base = temp_dir().join(format!("ttft-cas-{}", id()));
    create_dir_all(&base).expect("mkdir");

    // Inline group. The raw 64 KB payload rides every event.
    let project_inline = base.join("inline");
    create_dir_all(&project_inline).expect("mkdir");
    let runner_inline = measurement_runner(project_inline.to_str().unwrap());
    let session_inline = SessionId::new();
    let store_inline = runner_inline.store();
    seed_rounds(&*store_inline, session_inline, "start-cas-inline", None).await;
    run_turns(&runner_inline, session_inline).await;
    assert_eq!(
        boundary_events(&*store_inline, session_inline),
        0,
        "the inline group measured no compaction and no fold"
    );
    let rows_inline = read_timings(&runner_inline, session_inline);
    print_table("Inline (64 KB results ride whole)", &rows_inline);

    // Isolated group. The payload lives in the block store; the event
    // carries the marker. The retention tier serves the marker by age.
    let project_isolated = base.join("isolated");
    create_dir_all(&project_isolated).expect("mkdir");
    let runner_isolated = measurement_runner(project_isolated.to_str().unwrap());
    let session_isolated = SessionId::new();
    let store_isolated = runner_isolated.store();
    let backend_isolated = store_isolated.backend();
    seed_rounds(
        &*store_isolated,
        session_isolated,
        "start-cas-on",
        Some(backend_isolated),
    )
    .await;
    run_turns(&runner_isolated, session_isolated).await;
    assert_eq!(
        boundary_events(&*store_isolated, session_isolated),
        0,
        "the isolated group measured no compaction and no fold"
    );
    let rows_isolated = read_timings(&runner_isolated, session_isolated);
    print_table("Isolated (CAS externalized at seed)", &rows_isolated);

    // Hard assertion. The marker replaces each 64 KB payload with a few
    // hundred bytes, so the isolated request is well under the inline one.
    let req_inline = med_request(&rows_inline);
    let req_isolated = med_request(&rows_isolated);
    assert!(
        req_isolated * 4 < req_inline,
        "the isolated request ({req_isolated} bytes) is under a quarter of the inline ({req_inline} bytes)"
    );

    let med_inline = med_ms(&rows_inline, |r| r.headers_ms);
    let med_isolated = med_ms(&rows_isolated, |r| r.headers_ms);
    let gap = med_inline.saturating_sub(med_isolated);
    println!(
        "\nheaders_ms median gap: inline {} ms vs isolated {} ms (Δ {} ms).",
        med_inline, med_isolated, gap
    );

    remove_dir_all(&base).ok();
}
