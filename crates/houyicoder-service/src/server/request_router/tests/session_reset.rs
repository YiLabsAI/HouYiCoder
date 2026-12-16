//! The session reset clears the mapper that carries a turn's pending
//! reasoning sum, so a stale total cannot bleed into the next turn.

use super::super::*;
use futures::channel::mpsc;
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{Runner, ToolRegistry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_protocol::frontend::SessionId as FrontendSessionId;
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
use std::sync::Arc;

fn stub_runner() -> Arc<Runner> {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    Arc::new(Runner::new(
        store,
        Arc::new(FakeProvider::text("x")),
        ToolRegistry::new(),
        RunnerConfig::default(),
    ))
}

fn entry(session: SessionId, ts: u64, event: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts,
        prev_hash: None,
        event,
    }
}

/// A step accumulated before a session reset must not complete the next
/// turn's reasoning total, even when that turn opens without a user prompt.
#[tokio::test]
async fn test_reset_drops_pending_sum() {
    let session = SessionId::new();
    let mut server = Server::new(stub_runner(), session, Arc::new(DefaultModeGate::new()));
    let open = entry(session, 0, SessionEvent::UserInput { text: "old".into() });
    assert!(server.entry_notifications.map_entry(&open).is_none());
    let step = entry(
        session,
        0,
        SessionEvent::ModelStepTiming {
            turn: 1,
            step: 1,
            total_ms: 1000,
            ttft_ms: None,
            decode_ms: None,
            reasoning_ms: Some(9_000),
            response_ms: None,
            prepare_ms: None,
            headers_ms: None,
            request_bytes: None,
        },
    );
    assert!(server.entry_notifications.map_entry(&step).is_none());

    let (server_tx, _client_rx) = mpsc::channel::<String>(8);
    let (_client_tx, server_rx) = mpsc::channel::<String>(8);
    let mut io = FrameCarrier::new(server_tx, server_rx);
    server
        .dispatch_session_reset(
            &mut io,
            RequestId(1),
            FrontendSessionId::new(session.to_string()),
        )
        .await
        .expect("reset is acknowledged");

    let after = entry(
        session,
        0,
        SessionEvent::ModelStepTiming {
            turn: 2,
            step: 1,
            total_ms: 1000,
            ttft_ms: None,
            decode_ms: None,
            reasoning_ms: Some(700),
            response_ms: None,
            prepare_ms: None,
            headers_ms: None,
            request_bytes: None,
        },
    );
    assert!(server.entry_notifications.map_entry(&after).is_none());
    let done = entry(
        session,
        1_700_000_000_000,
        SessionEvent::RunCompleted {
            ms: Some(1_000),
            outcome: None,
            reasoning_ms: None,
            completed_at_ms: None,
        },
    );
    let notification = server
        .entry_notifications
        .map_entry(&done)
        .expect("the record maps");
    assert!(
        notification.params["reasoningMs"].is_null(),
        "the pre-reset sum is not this turn's reasoning: {:?}",
        notification.params
    );
}
