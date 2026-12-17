//! Assemble a serving ACP session: build a fresh runner or finish a resumed
//! one into the runner, live event route, session binding and facts, and
//! adapter the server drives. Shared by the new and load entry paths so both
//! produce the same adapter shape.

use std::env;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use houyicoder_context::SessionId;
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::multi_agent::bus_types::AgentBus;
use houyicoder_permission::ModeGate;
use houyicoder_protocol::acp_wire::AcpRequest;
use houyicoder_protocol::acp_wire::McpServer;
use houyicoder_protocol::acp_wire::NewSessionRequest;
use houyicoder_protocol::acpx::AcpxCapabilities;
use houyicoder_protocol::mcp::ScopedMcpServerConfig;
use houyicoder_service::acp::adapter::AcpAdapter;
use houyicoder_service::acp::adapter::SessionFacts;
use houyicoder_service::acp::adapter::SessionView;
use houyicoder_service::acp::adapter::session_config_options;
use houyicoder_service::acp::adapter::session_modes;
use houyicoder_service::acp::client::fs::ClientFsBridge;
use houyicoder_service::composition::AssembledRunner;
use houyicoder_service::composition::background_tasks::BackgroundTasks;
use houyicoder_service::composition::build_runner;
use houyicoder_service::composition::resolve_provider;
use houyicoder_service::composition::session_log_root;
use houyicoder_service::lifecycle::SessionLeaseStore;
use houyicoder_service::lsp::LspConnections;
use houyicoder_service::mcp::McpConnections;
use houyicoder_service::turn_events::TurnEvents;
use tokio::runtime::Handle;

use crate::composition::stop_background_tasks;
use crate::production_runner;
use crate::session::lock::SessionLock;
use crate::session::lock::StoreIdentity;

/// The pieces one ACP session needs, built for the workspace the client named.
pub(crate) struct AcpSessionParts {
    pub(crate) adapter: Arc<AcpAdapter>,
    pub(crate) runner: Arc<Runner>,
    pub(crate) gate: Arc<dyn ModeGate>,
    pub(crate) session: SessionId,
    pub(crate) events: TurnEvents,
    pub(crate) model_options: Vec<String>,
    pub(crate) background_tasks: Arc<BackgroundTasks>,
    pub(crate) bus: Option<Arc<AgentBus>>,
    /// The session's external tool servers, ended when the client closes.
    pub(crate) mcp: Option<Arc<McpConnections>>,
    /// The session's language servers, ended with the same close: a client
    /// disconnect must not leave their children behind.
    pub(crate) lsp: Option<Arc<LspConnections>>,
    /// The exclusive session lock, held for the whole connection and released
    /// when parts drops. Held here so both the new and load paths own it for
    /// the session's lifetime, not only until the runner is built.
    pub(crate) lease: SessionLock,
}

/// Build a runner over the disk store, either minting a fresh session id or
/// reusing one whose session directory was opened with no prompt yet.
pub(crate) fn build_fresh_runner(
    session: Option<SessionId>,
    workspace: Option<String>,
    model_override: Option<&str>,
    client_fs: Option<ClientFsBridge>,
    client_mcp: Vec<ScopedMcpServerConfig>,
) -> AssembledRunner {
    let provider = resolve_provider(workspace.as_deref());
    let mut options = production_runner(workspace, provider, model_override.map(str::to_string));
    options.session = session;
    options.client_fs = client_fs;
    options.client_mcp = client_mcp;
    // This entry assembles inside its own runtime's block_on, so the tool
    // servers start on that runtime rather than on a second pool.
    options.runtime = Handle::try_current().ok();
    build_runner(options)
}

/// Build the runner for a fresh session at the named workspace. The session
/// log, the sandbox, and the file tools are all rooted at this directory.
pub(crate) fn build_acp_session(
    workspace: Option<String>,
    model_override: Option<&str>,
    client_fs: Option<ClientFsBridge>,
    client_mcp: Vec<ScopedMcpServerConfig>,
) -> Result<AcpSessionParts, Box<dyn Error>> {
    let bundle = build_fresh_runner(None, workspace, model_override, client_fs, client_mcp);
    let lease = SessionLock::acquire(&bundle.session.to_string(), &session_log_root())?;
    // A fresh session's binding moves the context onto the workspace the
    // client names when session/new runs, so finish installs the binding and
    // leaves the built workspace as the starting point. finish also binds the
    // lock to the runner's store, so this path and the load path share it.
    Ok(finish_acp_session(bundle, lease, None, Vec::new()))
}

/// Finish an assembled runner into a serving session: install the live event
/// route, build the session binding and facts, attach the adapter, and hand
/// back the parts holding the session lock. The cwd is the workspace the
/// client named (None keeps the built one); the additional directories are
/// granted to the sandbox here, which is what carries them on the load path
/// where no session/new binding runs.
pub(crate) fn finish_acp_session(
    mut bundle: AssembledRunner,
    lease: SessionLock,
    cwd: Option<String>,
    additional_directories: Vec<String>,
) -> AcpSessionParts {
    let session = bundle.session;
    let gate: Arc<dyn ModeGate> = bundle.gate;
    // Record which store this lock stands for, so a later in-process check
    // (backfill, a host reclaim) recognizes the holder as this writer rather
    // than an external one. Both the new and load paths flow through here, so
    // neither can leave the lock store-unbound.
    if let Some(store) = bundle.runner.descriptor_store() {
        lease.bind(StoreIdentity::of(store.as_ref()));
    }
    // Route the run's live events before the runner is shared, so each
    // response delta, tool progress snapshot, and user notice reaches the
    // serve loop as a session/update instead of only the assembled message at
    // turn end.
    let events = TurnEvents::new();
    events.install_on(&mut bundle.runner);
    let model_options = acp_model_options(&bundle.runner);
    let runner = Arc::new(bundle.runner);
    // The ACP server has no frontend event stream to publish a task's state
    // into, but a command moved to the background still ends after the call
    // that started it: the runner is how its ending reaches the model.
    bundle.background_tasks.attach(None, &runner);
    // Move the context onto the workspace the client named and grant the extra
    // directories. A relative or absent cwd keeps the built workspace.
    if let Some(cwd) = &cwd {
        apply_workspace(runner.as_ref(), cwd, &additional_directories);
    }
    // The binding a session/new call resolves through. It answers with the
    // runner's own session id and moves the context onto the workspace a later
    // session/new names.
    let binding_runner = Arc::clone(&runner);
    let binding = Arc::new(move |params: &NewSessionRequest| {
        apply_workspace(
            binding_runner.as_ref(),
            &params.cwd,
            &params.additional_directories,
        );
        session
    });
    let facts_runner = Arc::clone(&runner);
    let facts_gate = Arc::clone(&gate);
    let facts_models = model_options.clone();
    let facts: SessionFacts = Arc::new(move || SessionView {
        modes: session_modes(facts_gate.as_ref()),
        config_options: session_config_options(facts_runner.as_ref(), &facts_models),
    });
    let adapter = Arc::new(
        AcpAdapter::new(AcpxCapabilities::default(), 1, SessionLeaseStore::new())
            .with_session_binding(binding)
            .with_session_facts(facts)
            .with_load_session(true),
    );
    AcpSessionParts {
        adapter,
        runner,
        gate,
        session,
        events,
        model_options,
        background_tasks: bundle.background_tasks,
        bus: bundle.bus,
        mcp: bundle
            .mcp
            .take()
            .map(|runtime| Arc::clone(&runtime.manager)),
        lsp: bundle.lsp,
        lease,
    }
}

/// Move the runner onto an absolute workspace and grant the extra directories
/// to the sandbox. A relative path names nothing a fence can pin to, so it is
/// kept as a warning rather than applied.
fn apply_workspace(runner: &Runner, cwd: &str, additional: &[String]) {
    let path = PathBuf::from(cwd);
    if path.is_absolute() {
        runner.switch_cwd(path);
    } else {
        tracing::warn!(cwd = %cwd, "cwd is not absolute; keeping the built workspace");
    }
    if let Some(sandbox) = runner.sandbox_session() {
        for dir in additional {
            let path = PathBuf::from(dir);
            if !path.is_absolute() {
                tracing::warn!(dir = %dir, "additional directory is not absolute; skipped");
                continue;
            }
            if let Err(e) = sandbox.add_working_dir(&path.to_string_lossy()) {
                tracing::warn!(dir = %dir, error = %e, "additional directory not granted");
            }
        }
    }
}

/// The model ids a client may switch to through session/set_config_option:
/// the settings catalog plus the runner's active model, so a resumed session
/// whose model is not in the catalog still has a row.
fn acp_model_options(runner: &Runner) -> Vec<String> {
    let (section, _) =
        houyicoder_config::load_model_section_from(&houyicoder_config::settings_path());
    let mut ids: Vec<String> = section.catalog.into_iter().map(|e| e.id).collect();
    let active = runner.active_model();
    if !ids.iter().any(|m| m == &active) {
        ids.push(active);
    }
    ids
}

/// The workspace a session/new request names, or the launch directory when the
/// request carries none. A relative path is not a workspace a fence can pin
/// to, so it falls back the same way.
pub(crate) fn workspace_for(
    request: &AcpRequest,
    project: Option<&str>,
) -> Result<Option<String>, String> {
    let params: NewSessionRequest = request
        .params
        .as_ref()
        .ok_or_else(|| "session/new carries no params".to_string())
        .and_then(|value| serde_json::from_value(value.clone()).map_err(|e| e.to_string()))?;
    if PathBuf::from(&params.cwd).is_absolute() {
        return Ok(Some(params.cwd));
    }
    tracing::warn!(cwd = %params.cwd, "session/new cwd is not absolute; keeping the launch workspace");
    Ok(project.map(str::to_string).or_else(|| {
        env::current_dir()
            .ok()
            .map(|dir| dir.to_string_lossy().into_owned())
    }))
}

/// The external tool servers the client named on this request. Both session
/// creation and load carry the same field, so one extractor serves both. A
/// present-but-invalid list is an error rather than a silent empty result:
/// the client asked for servers, so dropping them without a word hides a
/// problem the client can fix. Absence yields an empty list, the common case.
///
/// The list is bounded because each entry becomes a supervised child the host
/// launches on the client's word, and an empty name cannot be referenced by a
/// later call, so it is dropped rather than mounted under the empty key.
pub(crate) fn client_servers(request: &AcpRequest) -> Result<Vec<ScopedMcpServerConfig>, String> {
    const MAX_CLIENT_SERVERS: usize = 32;
    let Some(params) = request.params.as_ref() else {
        return Ok(Vec::new());
    };
    let Some(raw) = params.get("mcpServers") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let servers: Vec<McpServer> =
        serde_json::from_value(raw.clone()).map_err(|e| format!("bad mcpServers: {e}"))?;
    if servers.len() > MAX_CLIENT_SERVERS {
        return Err(format!(
            "too many mcpServers: {} exceeds the limit of {MAX_CLIENT_SERVERS}",
            servers.len()
        ));
    }
    Ok(servers
        .into_iter()
        .map(McpServer::into_scoped)
        .filter(|server| {
            if server.name.is_empty() {
                tracing::warn!("dropping an mcpServers entry with an empty name");
                false
            } else {
                true
            }
        })
        .collect())
}

/// Release one session's resources in teardown order. The runner is
/// aborted first so an active turn stops, then its background work,
/// children, and external servers are joined concurrently, and the lock
/// drops last. The lock must outlive every writer, so it is not
/// released until the joins confirm.
pub(crate) async fn shutdown_parts(parts: AcpSessionParts) {
    parts.runner.abort();
    parts.runner.shutdown_memory();
    let background_tasks = Arc::clone(&parts.background_tasks);
    let stop_background = async move { stop_background_tasks(&background_tasks).await };
    let children_runner = Arc::clone(&parts.runner);
    let dreams_runner = Arc::clone(&parts.runner);
    let join_children = async move { children_runner.join_children().await };
    let join_dreams = async move { dreams_runner.join_dreams(Duration::from_millis(500)).await };
    let mcp_shutdown = async {
        if let Some(manager) = parts.mcp {
            manager.shutdown().await;
        }
    };
    let lsp_shutdown = async {
        if let Some(manager) = parts.lsp {
            manager.shutdown().await;
        }
    };
    tokio::join!(
        stop_background,
        join_children,
        join_dreams,
        mcp_shutdown,
        lsp_shutdown
    );
    drop(parts.lease);
}

#[cfg(test)]
mod tests;
