//! Composition helpers for the TUI. The pure-stub app() returns an App with
//! no runner attached (used by Login tests and the fallback path). build_app()
//! wires the handoff the composition root built, so the working screen does
//! real chat: input spawns a run, the transcript is rebuilt from real session
//! entries, and approvals come from real interruptions.

pub(crate) mod terminal_guard;
pub(crate) mod terminal_title;
pub(crate) mod termination;

mod app_default;
mod placeholder;
pub mod suggestions;
mod switch;
mod worktree;
pub use app_default::app;
pub use placeholder::{context_view, help_text, release_notes};
pub use suggestions::suggestions_for;
pub use worktree::{WorktreeEntry, parse_worktrees};

use crate::agent_message::SessionMessage;
use crate::palette::PaletteState;
use crate::resume_picker::SessionCatalog;
use crate::session::Session;
use crate::session::SessionConnection;
use crate::session::identity::SessionIdentity;
use crate::session::persistence::SessionPersistence;
use crate::state::{App, Pane, Screen, ViewportMode};
use crate::transcript::snapshot::TranscriptSnapshot;
use crate::view::export_log::ExportLog;
use crate::view::trajectory_pane::TrajectoryLog;
use houyicoder_client::Client;
use houyicoder_platform::{HostOs, host_os};
use houyicoder_protocol::frontend::LoginMode;
use houyicoder_protocol::frontend::SessionId;
use houyicoder_protocol::frontend::status::{
    SANDBOX_LABEL_LINUX_LANDLOCK, SANDBOX_LABEL_MAC_SEATBELT, SANDBOX_LABEL_OFF,
    SANDBOX_LABEL_WINDOWS_JOB,
};
use std::env::current_dir;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::mpsc;
use tokio::runtime::{Builder, Runtime};

/// The platform sandbox label shown until the first status reply arrives.
pub(crate) fn default_sandbox_label() -> &'static str {
    match host_os() {
        HostOs::MacOs => SANDBOX_LABEL_MAC_SEATBELT,
        HostOs::Linux => SANDBOX_LABEL_LINUX_LANDLOCK,
        HostOs::Windows => SANDBOX_LABEL_WINDOWS_JOB,
        HostOs::Other => SANDBOX_LABEL_OFF,
    }
}

/// The session handoff the composition root (the CLI bin, or a test
/// pairing helper) builds and hands to the TUI: the protocol client the driver
/// task owns, the agent message channel the driver ships to, and the session
/// id. The runner + the permission gate stay with the server task — the TUI
/// holds no engine handle and no permission gate. The TUI never constructs
/// these itself; the composition root owns construction so the TUI stays a
/// presentation layer. The session values (client, channels, id, model) and
/// the host resources (trajectory, export, snapshot, catalog) travel here; the
/// frontend startup policy (skip-login, startup warnings, history path)
/// travels separately in FrontendStartup so the session commit does not mix
/// lifecycle domains.
pub struct SessionHandoff {
    /// The protocol client the driver task owns. Un-connected at hand-off;
    /// the driver performs the Hello handshake on spawn.
    pub client: Client,
    /// Sender cloned into the driver (permission asks + done + deltas routed
    /// from the wire). The TUI drains the receiver each poll tick.
    pub agent_tx: mpsc::Sender<SessionMessage>,
    /// Receiver drained by the TUI event loop each poll tick.
    pub agent_rx: mpsc::Receiver<SessionMessage>,
    /// The active session id (wire-typed). The engine session id is converted
    /// at the composition root, so the field and the production paths hold the
    /// wire type; only the test pairing helpers take the engine id.
    pub session: SessionId,
    /// The resolved model name, for the status bar display. The composition
    /// root resolves this; the TUI never calls the config layer itself.
    pub model: String,
    /// Injected trajectory source; None renders the empty trajectory state.
    pub trajectory_log: Option<Arc<dyn TrajectoryLog>>,
    /// Injected export source; None makes /export report unavailable in this session.
    pub export_log: Option<Arc<dyn ExportLog>>,
    /// Injected session-log snapshot for the search view; None falls back to the in-memory vec.
    pub snapshot: Option<Arc<dyn TranscriptSnapshot>>,
    /// The session catalog for the /resume picker. None in stub/test.
    pub session_catalog: Option<Arc<dyn SessionCatalog>>,
}

/// Frontend startup policy the composition root resolves and the TUI applies
/// to its Ui and Input owners, separate from the session commit. skip_login
/// sets the landing screen and login mode; startup_warnings land as initial
/// transcript system lines before any run output; history_path wires the
/// prompt-history file the Input owner reads and appends to. These are not
/// session data — a Session never carries them — so the bundle that builds a
/// Session does not carry them either.
pub struct FrontendStartup {
    pub skip_login: bool,
    pub startup_warnings: Vec<String>,
    pub history_path: PathBuf,
}

/// A shared tokio runtime for tests. Building a multi-thread runtime with
/// enabled drivers per test is expensive (tens of ms each); hundreds of tests
/// would spend seconds constructing runtimes. The runtime is read-only after
/// construction and tasks are independent (separate channels/runners), so
/// sharing the thread pool is safe.
pub fn shared_runtime() -> Arc<Runtime> {
    static RT: OnceLock<Arc<Runtime>> = OnceLock::new();
    RT.get_or_init(|| {
        Arc::new(
            Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .expect("tokio runtime"),
        )
    })
    .clone()
}

/// The session's original working directory as a display string, shown at the
/// top of the /permissions Workspace tab. Empty when the cwd cannot be read
/// (a sandboxed or stub context).
fn cwd_string() -> String {
    current_dir()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_default()
}

/// Attach a working-surface App to the session handoff the composition root built.
/// Spawns the long-lived client driver, which owns the protocol client,
/// performs Hello, and routes ordered server frames onto the agent channel.
/// Lands on the Login screen like app(), so the login flow is unchanged. The
/// frontend startup policy (skip-login, warnings, history path) is applied
/// after the session wiring so the session commit does not mix lifecycle
/// domains.
pub fn build_app(bundle: SessionHandoff, startup: FrontendStartup) -> App {
    let mut app = app();
    let SessionHandoff {
        client,
        agent_tx,
        agent_rx,
        session: session_id,
        model,
        trajectory_log,
        export_log,
        snapshot,
        session_catalog,
    } = bundle;
    let driver_agent_tx = agent_tx.clone();
    let live_session =
        SessionConnection::spawn(client, driver_agent_tx, agent_rx, &shared_runtime());
    app.sessions.current.sandbox = default_sandbox_label().to_string();
    app.sessions.current.capabilities.model.catalog.applied.id = model;
    app.sessions.current.identity.session_id = session_id;
    app.sessions.current.connection = Some(live_session);
    app.sessions.persistence = SessionPersistence {
        trajectory_log,
        export_log,
        snapshot,
    };
    app.sessions.catalog = session_catalog;
    app.apply_frontend_startup(startup);
    app
}

pub type ResumeBuilderRef =
    dyn Fn(&str) -> Result<(SessionHandoff, FrontendStartup), Box<dyn Error>>;

#[cfg(test)]
mod tests;
