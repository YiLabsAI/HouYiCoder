//! Unit coverage for the idle compaction handle and server entry points.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::channel::mpsc;
use houyicoder_async::CancellationToken;
use houyicoder_context::SessionId;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{Runner, ToolRegistry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_protocol::llm::{CompletionResponse, OutputItem, Usage, UsageProvenance};
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
use tokio::sync::watch;

use super::{IdleCompactionHandle, Server};
use crate::server::FrameCarrier;
use crate::server::test_support::stub_runner;

fn measured_response() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: "reply".into(),
        }],
        usage: Usage {
            input_tokens: 130_000,
            output_tokens: 10,
            total_tokens: 130_010,
            non_cached_input_tokens: 1_000,
            cache_read_input_tokens: 129_000,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            provenance: UsageProvenance::ALL_REPORTED,
        },
        model: "test".into(),
        finish_reason: None,
    }
}

#[tokio::test]
async fn test_idle_handle_cancels_task() {
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let finished = Arc::new(AtomicBool::new(false));
    let task_finished = Arc::clone(&finished);
    let (done_tx, done) = watch::channel(false);
    let task = tokio::spawn(async move {
        token.cancelled().await;
        task_finished.store(true, Ordering::Release);
        let _ = done_tx.send(true);
    });
    let handle = IdleCompactionHandle { cancel, done, task };
    let wait = handle.wait();
    handle.cancel.cancel();
    wait.await;
    assert!(
        finished.load(Ordering::Acquire),
        "the task observed cancellation"
    );
    handle.wait().await;
    handle.finish_or_cancel().await;
    assert!(
        finished.load(Ordering::Acquire),
        "cleanup joins a finished task"
    );
}

#[tokio::test]
async fn test_server_runs_idle_compaction() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let runner = Arc::new(Runner::new(
        store,
        Arc::new(FakeProvider::new(vec![measured_response()])),
        ToolRegistry::new(),
        RunnerConfig::default(),
    ));
    let session = SessionId::new();
    runner.run(session, "seed turn".into()).await.expect("turn");
    let mut server = Server::new(
        Arc::clone(&runner),
        session,
        Arc::new(DefaultModeGate::new()),
    );
    server.start_idle_compaction();
    assert!(server.idle_compaction.is_some());
    server.start_idle_compaction();
    let (tx, rx) = mpsc::channel(1024);
    let mut io = FrameCarrier::new(tx, rx);
    server
        .wait_for_idle_compaction(&mut io)
        .await
        .expect("idle wait completes");
    assert!(server.idle_compaction.is_none());
    server.cancel_idle_compaction().await;
}

#[tokio::test]
async fn test_server_skips_calm_idle() {
    let runner = stub_runner();
    let session = SessionId::new();
    let mut server = Server::new(runner, session, Arc::new(DefaultModeGate::new()));
    server.start_idle_compaction();
    assert!(server.idle_compaction.is_none());
    server.cancel_idle_compaction().await;
}
