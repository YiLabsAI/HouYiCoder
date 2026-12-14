//! What the composition root hands back: the runner plus the handles the
//! host renders and owns host-side state through.

use houyicoder_api::sandbox::SandboxSession;
use houyicoder_context::SessionId;
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::WorktreeController;
use houyicoder_core::agent::multi_agent::bus_types::AgentBus;
use houyicoder_core::snapshot::file_transaction::FileTransaction;
use houyicoder_permission::DefaultModeGate;
use houyicoder_provider::ProviderFacts;
use std::sync::Arc;
use tokio::sync::Notify;

use super::background_tasks::BackgroundTasks;
use crate::lsp::LspConnections;
use crate::mcp;
use crate::server::recap::RecapSession;

/// The runner plus the handles the host needs to render host-side state
/// without dispatching a tool call. Returned by build_runner and assemble;
/// the resume variants return ResumedRunner (this plus the restored model).
///
/// Deliberately not non-exhaustive, unlike the option structs: this is what
/// the root builds, so no caller constructs one, and the marker would only
/// stop a consumer from taking the whole value it was just handed.
pub struct AssembledRunner {
    pub runner: Runner,
    pub session: SessionId,
    pub gate: Arc<DefaultModeGate>,
    pub sandbox_session: Option<Arc<dyn SandboxSession>>,
    /// The write journal the file tools record through. Carried here so the
    /// server lists the same writes those tools made; None when the store
    /// keeps no root on disk.
    pub file_transaction: Option<Arc<FileTransaction>>,
    pub append_notify: Arc<Notify>,
    pub worktree_controller: Option<Arc<WorktreeController>>,
    /// The shared multi-agent bus; threaded to where the server is assembled so
    /// the fleet status relay can subscribe and emit agent status wire frames.
    pub bus: Option<Arc<AgentBus>>,
    /// What the provider was built from. Carried on the assembled runner rather
    /// than threaded separately: the resolution happens inside this root, and a
    /// caller that had to re-derive the facts would be a second source for the
    /// endpoint the status view reports.
    pub provider_facts: ProviderFacts,
    /// The session's recap state: when an idle session may be summarized and
    /// the request it makes. One instance per session so it outlives every
    /// connection; a session assembled without the feature enabled still
    /// carries it, inert.
    pub recap: Arc<RecapSession>,
    /// The registry the shell tool passes a command to when it outlives the
    /// foreground budget. Carried here so the server's assembly can attach the
    /// event stream and the runner once both exist, and so the server can
    /// answer the tasks requests from the same instance.
    pub background_tasks: Arc<BackgroundTasks>,
    /// The external tool servers this session started, when it started any.
    /// Held so a caller that owns the session's lifetime can end them.
    pub mcp: Option<mcp::McpRuntime>,
    /// The language servers this session configured, when any routable one
    /// exists. Registering starts nothing; the manager launches on first use
    /// and is held so a caller that owns the session's lifetime can end it.
    pub lsp: Option<Arc<LspConnections>>,
}

/// An assembled runner plus the model restored from a resumed session's
/// descriptor. The fresh path (build_runner) does not return a model — the
/// caller resolves it from the config layer; the resume path must return
/// the model the session was using, which may differ from the current
/// config default.
#[non_exhaustive]
pub struct ResumedRunner {
    pub assembled: AssembledRunner,
    pub model: String,
}
