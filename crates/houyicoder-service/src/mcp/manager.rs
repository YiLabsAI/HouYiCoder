//! The connection manager: one supervised task per configured server, a
//! shared view of every server's state for the views, and the policy that
//! turns a dropped connection into a bounded restart.
//!
//! A server's slots live in one map ordered by name, so the tool list and the
//! instruction blocks are stable regardless of which handshake finished
//! first. A change notification does not trigger a refetch immediately: the
//! first notice opens a short window and everything arriving inside it folds
//! into one refetch, which is what keeps a server that re-lists in a loop
//! from spending the host's turn on it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use houyicoder_api::launcher::ProcessLauncher;
use houyicoder_async::CancellationToken;
use houyicoder_protocol::mcp::{McpConnectionState, McpTransportKind, ScopedMcpServerConfig};
use rmcp::RoleClient;
use rmcp::model::Resource;
use rmcp::model::Tool;
use rmcp::service::Peer;
use tokio::sync::RwLock;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::sleep_until;
use tokio::time::timeout;

use futures::future::join_all;

use super::client::{ClientEvent, LaunchedMcpServer, McpClientError, launch_stdio};
use super::http;
use super::liveness::RestartPolicy;
use crate::child_process::{STDERR_TAIL_LINES, StderrTail};

/// The budget every task gets before the reaper aborts it during shutdown.
/// Kept under the host shutdown budget so a task's own deadline fires first.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1500);

/// The windows and limits one manager runs with. Production uses the
/// defaults; a test injects millisecond values so no assertion waits on a
/// wall clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTimings {
    /// How long the first change notice waits for its siblings before the
    /// refetch runs.
    pub notice_window: Duration,
    /// How long a launch may spend in the handshake before it counts as
    /// failed.
    pub handshake_timeout: Duration,
    /// How often a connected server's transport is checked for closure.
    pub liveness_poll: Duration,
    /// How long a connection must stay up before its restart count resets. A
    /// connection that drops sooner is part of the same failure storm.
    pub stable_after: Duration,
    /// How long a closing handshake may take before the connection is
    /// dropped without one.
    pub close_timeout: Duration,
    /// How a dropped connection is retried.
    pub restart: RestartPolicy,
}

impl Default for McpTimings {
    fn default() -> Self {
        Self {
            notice_window: Duration::from_millis(50),
            handshake_timeout: Duration::from_secs(15),
            liveness_poll: Duration::from_millis(500),
            stable_after: Duration::from_secs(30),
            close_timeout: Duration::from_secs(2),
            restart: RestartPolicy::default(),
        }
    }
}

/// One server's shared view, what the views render and what the tool
/// adapter calls through.
pub(crate) struct ServerSlot {
    pub(crate) config: ScopedMcpServerConfig,
    pub(crate) state: McpConnectionState,
    pub(crate) tools: Vec<Tool>,
    pub(crate) resources: Vec<Resource>,
    pub(crate) instructions: Option<String>,
    pub(crate) server_version: Option<String>,
    pub(crate) stderr: StderrTail,
    pub(crate) peer: Option<Peer<RoleClient>>,
    /// Monotonic control sequence bumped under the slot write lock whenever
    /// reconnect or set_enabled changes the desired state. Reading enabled
    /// and updating the receiver under the slot read lock prevents a
    /// disable/enable race from stranding the supervisor parked.
    wake: Option<watch::Sender<u64>>,
    /// The runtime switch the user flips from the /mcp pane. Starts as the
    /// configuration's own answer, so a disabled entry parks its supervisor
    /// instead of launching.
    enabled: bool,
    /// True when an untrusted workspace holds a project-scope entry off, so
    /// enabling it is refused rather than merely undoable.
    locked: bool,
    /// Capabilities advertised by the active peer, so later change notices do
    /// not wait out a listing window for an endpoint the server never declared.
    serves_tools: bool,
    serves_resources: bool,
    /// The connection's roots flag, set once the server asked which
    /// directories the session works in. Replaced with the fresh
    /// connection's flag on every publish.
    roots_served: Arc<AtomicBool>,
}

/// The manager itself. Cloning shares the slots and the cancellation token,
/// so the supervisor tasks and the handles a view holds see one state.
#[derive(Clone)]
pub struct McpConnections {
    launcher: Arc<dyn ProcessLauncher>,
    workspace_root: Arc<Path>,
    timings: McpTimings,
    slots: Arc<RwLock<BTreeMap<String, ServerSlot>>>,
    cancel: CancellationToken,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    /// Bumped whenever the connected tool set changes, so the tool view can
    /// rebuild the moment a server connects, reconnects, or goes away
    /// instead of polling for a difference.
    generation: Arc<watch::Sender<u64>>,
}

impl McpConnections {
    /// A manager over one launcher and one workspace, with the given windows.
    pub fn new(
        launcher: Arc<dyn ProcessLauncher>,
        workspace_root: Arc<Path>,
        timings: McpTimings,
    ) -> Self {
        let (generation, _) = watch::channel(0);
        Self {
            launcher,
            workspace_root,
            timings,
            slots: Arc::new(RwLock::new(BTreeMap::new())),
            cancel: CancellationToken::new(),
            tasks: Arc::new(Mutex::new(Vec::new())),
            generation: Arc::new(generation),
        }
    }

    /// A receiver that fires once per change to the connected tool set.
    pub(crate) fn change_receiver(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }

    /// Announce that the connected tool set changed. Sending is best effort:
    /// no receiver means no tool source is subscribed, not an error.
    fn announce_change(&self) {
        self.generation.send_modify(|generation| *generation += 1);
    }

    /// Track a task the manager owns, so shutdown waits for it like the
    /// supervisors.
    pub(crate) fn track(&self, task: JoinHandle<()>) {
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.push(task);
        }
    }

    /// Stop every server: cancel their services, wait for their tasks, and
    /// let the launcher's on-drop kill end each process group. All tasks
    /// join concurrently under one shared deadline so a slow server does
    /// not block the rest.
    pub async fn shutdown(&self) {
        self.cancel.cancel();
        let tasks: Vec<JoinHandle<()>> = match self.tasks.lock() {
            Ok(mut tasks) => tasks.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        join_all(tasks.into_iter().map(|mut task| async move {
            match timeout(SHUTDOWN_TIMEOUT, &mut task).await {
                Ok(result) => drop(result),
                Err(_) => {
                    task.abort();
                    drop(task.await);
                }
            }
        }))
        .await;
    }

    /// The supervisor for one server.
    async fn supervise(&self, name: String, mut wake: watch::Receiver<u64>) {
        let mut attempt = 0u32;
        loop {
            let Some(config) = self.next_enabled_config(&name, &mut wake).await else {
                return;
            };
            self.set_state_if_enabled(&name, McpConnectionState::Pending)
                .await;
            let mut live = match self.connect(&config).await {
                Ok(live) => live,
                Err(error) => {
                    // A server that asked for credentials cannot be helped by
                    // retrying, so the state says so and the supervisor waits
                    // for a user reconnect either way. A concurrent disable
                    // keeps its own Disabled state instead of being overwritten.
                    self.set_state_if_enabled(&name, state_after_launch_error(error))
                        .await;
                    if !self.wait_wake(&mut wake).await {
                        return;
                    }
                    attempt = 0;
                    continue;
                }
            };
            self.mark_connected(&name, &mut live).await;
            let connected_at = Instant::now();
            let end = self.serve_until_end(&name, &mut live, &mut wake).await;
            // A connection that stayed up past the stability window resets
            // the count; one that dropped sooner joins the same storm.
            if connected_at.elapsed() >= self.timings.stable_after {
                attempt = 0;
            }
            drop(
                live.service
                    .close_with_timeout(self.timings.close_timeout)
                    .await,
            );
            match end {
                ServeEnd::Shutdown => return,
                ServeEnd::Wake => {
                    // The user asked for a fresh handshake: the old peer and
                    // its tools go now, so a relaunch that fails cannot leave
                    // the source advertising a server nothing is behind.
                    self.forget_connection(&name).await;
                }
                ServeEnd::Closed => {
                    self.forget_connection(&name).await;
                    attempt += 1;
                    if !self.wait_restart(&name, &mut attempt, &mut wake).await {
                        return;
                    }
                }
            }
        }
    }

    /// Wait until the named slot is enabled and return its config, or None on
    /// shutdown or slot removal. Reading enabled and marking the control
    /// sequence under one read lock closes the window between checking the
    /// switch and parking on the next change.
    async fn next_enabled_config(
        &self,
        name: &str,
        wake: &mut watch::Receiver<u64>,
    ) -> Option<ScopedMcpServerConfig> {
        loop {
            let state = {
                let slots = self.slots.read().await;
                let slot = slots.get(name)?;
                wake.borrow_and_update();
                slot.enabled.then(|| slot.config.clone())
            };
            if let Some(config) = state {
                return Some(config);
            }
            if !self.wait_wake(wake).await {
                return None;
            }
        }
    }

    /// Wait through one reconnect backoff step or park in Failed once retries
    /// are exhausted. Shutdown ends the wait immediately; a control signal
    /// interrupts backoff and resets the attempt counter.
    async fn wait_restart(
        &self,
        name: &str,
        attempt: &mut u32,
        wake: &mut watch::Receiver<u64>,
    ) -> bool {
        match self.timings.restart.delay(*attempt) {
            Some(delay) => {
                self.set_state_if_enabled(
                    name,
                    McpConnectionState::Reconnecting { attempt: *attempt },
                )
                .await;
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => false,
                    changed = wake.changed() => {
                        if changed.is_err() {
                            return false;
                        }
                        wake.borrow_and_update();
                        *attempt = 0;
                        true
                    }
                    _ = sleep(delay) => true,
                }
            }
            None => {
                self.set_state_if_enabled(
                    name,
                    McpConnectionState::Failed {
                        error: "the connection kept dropping".into(),
                    },
                )
                .await;
                if !self.wait_wake(wake).await {
                    return false;
                }
                *attempt = 0;
                true
            }
        }
    }

    /// Launch one server and wait out its handshake inside the window, or
    /// name why it did not arrive. A shutdown ends the wait immediately, so a
    /// session close never has to outlast a slow handshake.
    async fn connect(
        &self,
        config: &ScopedMcpServerConfig,
    ) -> Result<LaunchedMcpServer, McpClientError> {
        let launch = async {
            match config.transport.kind {
                McpTransportKind::Stdio => {
                    launch_stdio(
                        &self.launcher,
                        &config.transport,
                        self.workspace_root.clone(),
                    )
                    .await
                }
                McpTransportKind::Http => {
                    http::launch_http(
                        &self.launcher,
                        &config.transport,
                        self.workspace_root.clone(),
                    )
                    .await
                }
            }
        };
        let launched = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                return Err(McpClientError::Serve("the manager is shutting down".into()));
            }
            launched = timeout(self.timings.handshake_timeout, launch) => launched,
        };
        match launched {
            Ok(result) => result,
            Err(_elapsed) => Err(McpClientError::Serve("the handshake timed out".into())),
        }
    }

    /// Fetch the server's identity, instructions, tools, and resources, and
    /// publish them to the shared view. Only capabilities the server declared
    /// in initialize are queried, so a server without resources never stalls
    /// the startup for a full handshake window. A disable or shutdown that
    /// lands while the listing runs keeps its answer and nothing is published.
    async fn mark_connected(&self, name: &str, live: &mut LaunchedMcpServer) {
        if !self.slot_enabled(name).await {
            return;
        }
        let info = live.service.peer_info();
        // Default tools to true if peer_info is absent because tools are the
        // primary capability; resources require explicit declaration so a
        // tools-only server never stalls the handshake waiting on resources/list.
        let has_tools = info.as_ref().is_none_or(|i| i.capabilities.tools.is_some());
        let has_resources = info
            .as_ref()
            .is_some_and(|i| i.capabilities.resources.is_some());
        let peer = live.peer().clone();
        let budget = self.timings.handshake_timeout;
        let fetch = async {
            let tools = async {
                if has_tools {
                    list_all_tools_bounded(&peer, budget).await
                } else {
                    Some(Vec::new())
                }
            };
            let resources = async {
                if has_resources {
                    list_all_resources_bounded(&peer, budget).await
                } else {
                    Some(Vec::new())
                }
            };
            tokio::join!(tools, resources)
        };
        let (tools, resources) = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return,
            listed = fetch => listed,
        };
        let tools = tools.unwrap_or_default();
        let mut slots = self.slots.write().await;
        let Some(slot) = slots.get_mut(name) else {
            return;
        };
        // The second read of the switch closes the window between the
        // pre-listing check and this write: a disable during the listing
        // already wrote Disabled, and publishing over it would re-advertise
        // the tools the user just turned off.
        if !slot.enabled {
            return;
        }
        slot.state = McpConnectionState::Connected;
        slot.peer = Some(peer);
        slot.roots_served = Arc::clone(&live.roots_served);
        slot.serves_tools = has_tools;
        slot.serves_resources = has_resources;
        slot.tools = tools;
        // A fresh connection is a new server identity, so an unanswered
        // resource listing starts empty rather than carrying the previous
        // connection's list.
        slot.resources = resources.unwrap_or_default();
        slot.instructions = info.as_ref().and_then(|i| i.instructions.clone());
        slot.server_version = info
            .as_ref()
            .and_then(|i| i.server_info.as_ref().map(|s| s.version.clone()));
        drop(slots);
        // A reconnect hands out a new peer, so the tools must be rebuilt
        // even when the names are unchanged.
        self.announce_change();
    }

    /// Run the connection until it ends, folding change notices into one
    /// refetch per window.
    async fn serve_until_end(
        &self,
        name: &str,
        live: &mut LaunchedMcpServer,
        wake: &mut watch::Receiver<u64>,
    ) -> ServeEnd {
        let mut pending: BTreeSet<NoticeKind> = BTreeSet::new();
        let mut window = None;
        loop {
            let deadline = window.unwrap_or_else(|| Instant::now() + self.timings.notice_window);
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return ServeEnd::Shutdown,
                changed = wake.changed() => {
                    if changed.is_ok() {
                        wake.borrow_and_update();
                        return ServeEnd::Wake;
                    }
                    return ServeEnd::Shutdown;
                }
                _ = sleep_until_deadline(window, deadline), if window.is_some() => {
                    self.refetch(name, live, &pending).await;
                    pending.clear();
                    window = None;
                }
                _ = sleep(self.timings.liveness_poll) => {
                    if live.peer().is_transport_closed() {
                        return ServeEnd::Closed;
                    }
                }
                event = live.events.recv() => match event {
                    Some(event) => {
                        if let Some(kind) = NoticeKind::from_event(event) {
                            pending.insert(kind);
                            if window.is_none() {
                                window = Some(Instant::now() + self.timings.notice_window);
                            }
                        }
                    }
                    None => return ServeEnd::Closed,
                },
            }
        }
    }

    /// Refetch what the received notices named, and publish the result.
    async fn refetch(
        &self,
        name: &str,
        live: &mut LaunchedMcpServer,
        pending: &BTreeSet<NoticeKind>,
    ) {
        let (serves_tools, serves_resources) = {
            let slots = self.slots.read().await;
            let Some(slot) = slots.get(name) else {
                return;
            };
            if !slot.enabled {
                return;
            }
            (slot.serves_tools, slot.serves_resources)
        };
        let want_tools = serves_tools && pending.contains(&NoticeKind::Tools);
        let want_resources = serves_resources && pending.contains(&NoticeKind::Resources);
        if !want_tools && !want_resources {
            return;
        }
        let peer = live.peer().clone();
        let budget = self.timings.handshake_timeout;
        let refresh = async {
            let tools = async {
                if !want_tools {
                    return None;
                }
                list_all_tools_bounded(&peer, budget).await
            };
            let resources = async {
                if !want_resources {
                    return None;
                }
                list_all_resources_bounded(&peer, budget).await
            };
            tokio::join!(tools, resources)
        };
        // A listing that does not answer is not a listing of nothing, so only
        // an answer replaces what the slot already knows.
        let (tools, resources) = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return,
            listed = refresh => listed,
        };
        let mut changed = false;
        let mut slots = self.slots.write().await;
        if let Some(slot) = slots.get_mut(name) {
            // A disable that landed while the refetch ran already cleared the
            // slot; publishing stale results over it would re-expose tools or
            // resources the user turned off.
            if !slot.enabled {
                return;
            }
            if let Some(tools) = tools {
                slot.tools = tools;
                changed = true;
            }
            if let Some(resources) = resources {
                slot.resources = resources;
                changed = true;
            }
        }
        drop(slots);
        if changed {
            self.announce_change();
        }
    }

    /// Drop a server's peer and what it served after the connection ended,
    /// and announce the change so nothing keeps addressing a dead transport.
    async fn forget_connection(&self, name: &str) {
        let mut slots = self.slots.write().await;
        if let Some(slot) = slots.get_mut(name) {
            slot.peer = None;
            slot.tools.clear();
            slot.resources.clear();
            slot.instructions = None;
        }
        drop(slots);
        self.announce_change();
    }

    async fn wait_wake(&self, wake: &mut watch::Receiver<u64>) -> bool {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => false,
            result = wake.changed() => {
                if result.is_ok() {
                    wake.borrow_and_update();
                    true
                } else {
                    false
                }
            }
        }
    }

    async fn set_state_if_enabled(&self, name: &str, state: McpConnectionState) {
        let mut slots = self.slots.write().await;
        if let Some(slot) = slots.get_mut(name)
            && slot.enabled
        {
            slot.state = state;
        }
    }

    /// A token that fires when the manager shuts down. It is a child of the
    /// manager's own, so a watcher that cancels it ends its own wait without
    /// stopping the servers.
    pub(crate) fn watch_stop(&self) -> CancellationToken {
        self.cancel.child_token()
    }
}

/// All pages of tools one server lists, bounded by the handshake window.
/// None means the listing failed or timed out, so a refresh keeps what the
/// slot already knows.
async fn list_all_tools_bounded(peer: &Peer<RoleClient>, budget: Duration) -> Option<Vec<Tool>> {
    match timeout(budget, peer.list_all_tools()).await {
        Ok(Ok(tools)) => Some(tools),
        Ok(Err(error)) => {
            tracing::warn!(%error, "a server's tool listing failed; the known list is kept");
            None
        }
        Err(_) => {
            tracing::warn!("a server's tool listing timed out; the known list is kept");
            None
        }
    }
}

/// All pages of resources one server lists, bounded by the handshake window.
/// None means the server did not answer, which is not the same as an empty
/// list: a refresh that gets None keeps what the slot already knows.
async fn list_all_resources_bounded(
    peer: &Peer<RoleClient>,
    budget: Duration,
) -> Option<Vec<Resource>> {
    match timeout(budget, peer.list_all_resources()).await {
        Ok(Ok(resources)) => Some(resources),
        Ok(Err(error)) => {
            tracing::warn!(%error, "a server's resource listing failed; the known list is kept");
            None
        }
        Err(_) => {
            tracing::warn!("a server's resource listing timed out; the known list is kept");
            None
        }
    }
}

/// Why the serve loop ended.
enum ServeEnd {
    /// The manager is shutting down.
    Shutdown,
    /// The user asked for a reconnect.
    Wake,
    /// The transport closed.
    Closed,
}

/// What one notice asked to refresh. Prompt-list changes are ignored until
/// prompt forwarding is connected, so they do not open an empty refetch window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NoticeKind {
    Tools,
    Resources,
}

impl NoticeKind {
    fn from_event(event: ClientEvent) -> Option<Self> {
        match event {
            ClientEvent::ToolListChanged => Some(Self::Tools),
            ClientEvent::ResourceListChanged => Some(Self::Resources),
            ClientEvent::PromptListChanged => None,
        }
    }
}

/// The state a server's view records after a launch that did not connect.
fn state_after_launch_error(error: McpClientError) -> McpConnectionState {
    match error {
        McpClientError::NeedsAuth(reason) => McpConnectionState::NeedsAuth { reason },
        other => McpConnectionState::Failed {
            error: other.to_string(),
        },
    }
}

/// Wait for a window deadline, or forever when no window is open. A pending
/// sleep in a select arm needs a future even when the guard is false, so the
/// closed case parks instead of spinning.
async fn sleep_until_deadline(window: Option<Instant>, deadline: Instant) {
    match window {
        Some(_) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

mod control;
mod views;
pub(crate) use views::{instructions_block, name_in_scope};

#[cfg(test)]
pub(crate) mod tests;
