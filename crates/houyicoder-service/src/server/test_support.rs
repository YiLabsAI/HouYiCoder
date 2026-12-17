//! Shared helpers for service unit tests: a runner over an in-memory store,
//! the frame helpers a served connection drains, and the yield-until wait
//! background task tests use.

use futures::StreamExt;
use futures::channel::mpsc;
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::ToolRegistry;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::envelope::ServerFrame;
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::yield_now;
use tokio::time::timeout;

/// A runner over an in-memory store whose stub provider answers every model
/// call with the same short text.
pub(crate) fn stub_runner() -> Arc<Runner> {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    Arc::new(Runner::new(
        store,
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    ))
}

/// Decode the next server frame written to the test channel.
pub(crate) async fn recv_frame(rx: &mut mpsc::Receiver<String>) -> ServerFrame {
    let line = rx.next().await.expect("the server sent a frame");
    serde_json::from_str(&line).expect("frame decodes")
}

/// Decode the next server frame under a deadline, so a routing path that
/// sends nothing fails with its own message instead of a harness timeout.
pub(crate) async fn recv_frame_within(
    rx: &mut mpsc::Receiver<String>,
    deadline: Duration,
) -> ServerFrame {
    match timeout(deadline, recv_frame(rx)).await {
        Ok(frame) => frame,
        Err(_) => panic!("no server frame arrived within {deadline:?}"),
    }
}

/// Yield to the runtime until the condition holds, failing after a bounded
/// number of polls instead of hanging on a state that never arrives.
pub(crate) async fn wait_until(mut reached: impl FnMut() -> bool) {
    for _ in 0..500 {
        if reached() {
            return;
        }
        yield_now().await;
    }
    panic!("condition was not reached");
}
