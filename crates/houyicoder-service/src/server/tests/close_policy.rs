//! Tests for the client-disconnect policy: a local session settles the
//! active turn, a serve daemon abandons it so the reattached client finds
//! the session still running.

use super::super::Server;
use super::super::turn_loop::OnClose;
use houyicoder_api::provider::ModelProvider;
use houyicoder_context::SessionId;
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::ToolRegistry;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_provider::FakeProvider;
use houyicoder_session::SessionStore;
use std::sync::Arc;

fn server() -> Server {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("test"));
    let runner = Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig::default(),
    );
    Server::new(
        Arc::new(runner),
        SessionId::new(),
        Arc::new(DefaultModeGate::new()),
    )
}

/// The default server abandons the turn on disconnect (serve daemon).
#[test]
fn test_default_close_policy() {
    assert_eq!(server().close_policy(), OnClose::Abandon);
}

/// A local server settles the turn on disconnect (TUI/ACP exit).
#[test]
fn test_local_close_policy() {
    assert_eq!(
        server().with_complete_on_close(true).close_policy(),
        OnClose::Complete
    );
}

/// Setting the flag false keeps the abandon policy.
#[test]
fn test_settle_flag_false() {
    assert_eq!(
        server().with_complete_on_close(false).close_policy(),
        OnClose::Abandon
    );
}
