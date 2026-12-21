//! TUI fixtures for rendered output, session connections, and snapshots.

#![cfg(test)]

use std::io::{self, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use std::io::Error;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use houyicoder_api::provider::ModelProvider;
use houyicoder_async::PFut;
use houyicoder_client::{Client, InProcTransport, Transport};
use houyicoder_core::SessionId as EngineSessionId;
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::ToolRegistry;
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::frontend::agents::{AgentEntry, AgentPrompt};
use houyicoder_protocol::frontend::model::{
    AppliedModel, ContextWindow, ContextWindowSource, EffortCapability, FastModeAvailability,
    ModelCatalog, ModelCatalogEntry, ModelChoice, ModelDisplayCapabilities, ResolvedModel,
    SpeedMode,
};
use houyicoder_protocol::frontend::worktree::WorktreePreviewView;
use houyicoder_protocol::handshake::Hello;
use houyicoder_protocol::llm::EffortLevel;
use houyicoder_provider::FakeProvider;
use houyicoder_service::server::{EventSequencer, FrameCarrier, Server};
use houyicoder_session::SessionStore;
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
use std::env::temp_dir;
use tokio::sync::Notify;

use crate::agent_message::{ConnectionEvent, SessionMessage};
use crate::app::apply_selection_overlay;
use crate::composition::app as composition_app;
use crate::composition::{FrontendStartup, SessionHandoff, build_app, shared_runtime};
use crate::keys::handle_working;
use crate::records::TranscriptLine;
use crate::session::SessionConnection;
use crate::state::{App, Pane, Screen};
use crate::transcript::rows::NamedRows;
use crate::transcript::snapshot::{
    ReadError, ScanProgress, SnapshotLoad, TranscriptSnapshot, WindowLoad,
};
use crate::view::draw;
use houyicoder_protocol::envelope::ClientFrame;
use houyicoder_protocol::envelope::RequestEnvelope;
use houyicoder_protocol::frontend::FrontendRequest;
use houyicoder_protocol::frontend::SessionId;
use std::future::pending;
use std::sync::mpsc::channel;
use std::time::Instant;

/// Render the app to a TestBackend terminal of the given size and return the
/// buffer content as plain text (one line per row, trailing spaces trimmed).
pub(crate) fn render_text(app: &App, w: u16, h: u16) -> String {
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).expect("test backend");
    term.draw(|f| {
        draw(f, app);
        apply_selection_overlay(f, app);
    })
    .expect("draw");
    dump_buffer(term.backend().buffer())
}

/// Render through the production frame handoff: stage the frame aside, draw
/// into the fresh one, then complete it, exactly as the terminal writer does per
/// frame. A test that must prove behavior holds when the layout is cleared
/// between frames renders this way rather than with render_text, which draws
/// into the live frame.
pub(crate) fn render_text_staged(app: &mut App, w: u16, h: u16) -> String {
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).expect("test backend");
    let published = app.ui.stage_frame();
    let drawn = term
        .draw(|f| {
            draw(f, app);
            apply_selection_overlay(f, app);
        })
        .map_err(Error::other);
    app.ui.complete_frame(published, drawn).expect("draw");
    dump_buffer(term.backend().buffer())
}

/// Render the app and return the raw buffer so tests can assert on cell STYLE
/// (fg color, modifiers) — not just the text. The text-dump helper above strips
/// style, so color/animation (the border shimmer, the spinner glimmer) can only
/// be verified at the cell level, which is the kind of real-interaction check
/// the text-assertion tests missed.
pub(crate) fn render_buffer(app: &App, w: u16, h: u16) -> Buffer {
    let backend = TestBackend::new(w, h);
    let mut term = Terminal::new(backend).expect("test backend");
    term.draw(|f| {
        draw(f, app);
        apply_selection_overlay(f, app);
    })
    .expect("draw");
    term.backend().buffer().clone()
}

/// Read out a ratatui buffer as plain text rows.
pub(crate) fn dump_buffer(buf: &Buffer) -> String {
    let area = buf.area();
    let mut rows: Vec<String> = Vec::with_capacity(area.height as usize);
    for y in 0..area.height {
        let mut row = String::with_capacity(area.width as usize);
        for x in 0..area.width {
            let cell = buf.cell((x, y)).expect("cell");
            row.push_str(cell.symbol());
        }
        rows.push(row.trim_end().to_string());
    }
    rows.join("\n")
}

/// A test-only TranscriptSnapshot returning a prebuilt load. Lets tests
/// exercise the search-view load path (enter calls load) without a real
/// session log + backend. Also supports the byte-window path: when log_bytes
/// is over the threshold, enter_search_view calls tail_window instead of
/// load. For single-window tests, window_lines + window_start build that one
/// window; for multi-window scan tests, windows (oldest first, each with its
/// byte range) drives tail_window/window/window_before. scan_steps simulates
/// a multi-chunk full scan (0 = never done, for the Esc-interrupt test).
pub(crate) struct MockSnapshot {
    pub lines: Vec<TranscriptLine>,
    pub log_bytes: u64,
    pub truncated: bool,
    pub skipped: usize,
    pub window_lines: Vec<TranscriptLine>,
    pub window_start: u64,
    pub windows: Vec<WindowLoad>,
    pub scan_steps: u32,
    pub scan_calls: AtomicU32,
}

impl MockSnapshot {
    /// Find the window whose [start, next) range precedes from_byte (its
    /// next_offset == from_byte).
    fn win_before(&self, from_byte: u64) -> WindowLoad {
        self.windows
            .iter()
            .rev()
            .find(|w| w.next_offset == from_byte)
            .cloned()
            .unwrap_or_default()
    }
    fn win_at(&self, anchor: u64) -> WindowLoad {
        self.windows
            .iter()
            .find(|w| w.start_offset == anchor)
            .cloned()
            .unwrap_or_default()
    }
}

impl TranscriptSnapshot for MockSnapshot {
    fn log_size(&self) -> u64 {
        self.log_bytes
    }
    fn load(&self, _max_bytes: u64) -> SnapshotLoad {
        SnapshotLoad {
            // The lines this fake hands out were not read from a log, so no
            // entry named them and each takes its position as its name.
            rows: NamedRows::from_lines(self.lines.clone()),
            skipped: self.skipped,
            truncated: self.truncated,
        }
    }
    fn tail_window(&self, _max_bytes: u64) -> Result<WindowLoad, ReadError> {
        if let Some(last) = self.windows.last() {
            return Ok(last.clone());
        }
        Ok(WindowLoad {
            rows: NamedRows::from_lines(self.window_lines.clone()),
            start_offset: self.window_start,
            next_offset: self.log_bytes,
            skipped: 0,
            bytes_total: self.log_bytes,
        })
    }
    fn window(&self, anchor: u64, _max_bytes: u64) -> WindowLoad {
        if !self.windows.is_empty() {
            return self.win_at(anchor);
        }
        WindowLoad::default()
    }
    fn window_before(&self, from_byte: u64, _max_bytes: u64) -> Result<WindowLoad, ReadError> {
        if !self.windows.is_empty() {
            return Ok(self.win_before(from_byte));
        }
        Ok(WindowLoad::default())
    }
    fn scan_chunk(&self) -> ScanProgress {
        let n = self.scan_calls.load(Ordering::Relaxed) + 1;
        self.scan_calls.store(n, Ordering::Relaxed);
        let done = self.scan_steps > 0 && n >= self.scan_steps;
        let total = self.log_bytes;
        let scanned = if done {
            total
        } else {
            (n as u64) * 4 * 1024 * 1024
        };
        ScanProgress {
            scanned_bytes: scanned.min(total),
            total_bytes: total,
            done,
        }
    }
    fn byte_at(&self, _event_idx: usize) -> Option<u64> {
        // The mock drives the windowed path from prebuilt windows; it models no
        // event-to-offset index, so no offset is known.
        None
    }
    fn event_count(&self) -> Option<usize> {
        None
    }
}

/// A working-screen App for tests (no runner, disconnected).
pub(crate) fn working_app() -> App {
    let mut app = composition_app();
    app.ui.navigation.screen = Screen::Working;
    app
}

/// One delegatable type as the /agents pane receives it: the shown fields
/// only, with everything unset left to inherit the caller's.
pub(crate) fn agent_entry(subagent_type: &str, when_to_use: &str) -> AgentEntry {
    AgentEntry {
        subagent_type: subagent_type.to_string(),
        when_to_use: when_to_use.to_string(),
        tools: None,
        disallowed_tools: Vec::new(),
        model: None,
        effort: None,
        system_prompt: AgentPrompt::InheritParent,
    }
}

/// The directory a fixture worktree row names, for the verbs that ask the
/// host about it. The preview answers the same string.
pub(crate) fn worktree_path(name: &str) -> String {
    format!("/some/repo/{name}")
}

/// One removal preview as the host answers it: dirty and untracked files, an
/// ignored build directory, an unmerged branch two commits ahead of dev, and a
/// branch the removal deletes with the tree.
pub(crate) fn worktree_preview(name: &str) -> WorktreePreviewView {
    WorktreePreviewView {
        name: name.to_string(),
        path: worktree_path(name),
        branch: format!("worktree-{name}"),
        head: "abcdef0".to_string(),
        tracked_dirty: 2,
        untracked: 1,
        ignored_build_dirs: vec!["target".to_string()],
        ignored_unknown: 3,
        merged: false,
        base_branch: Some("dev".to_string()),
        unmerged_commits: Some(2),
        leased: false,
        locked: false,
        branch_deletable: true,
        token: "digest-1".to_string(),
    }
}

/// Install the delegatable types a fixture session has received, name and
/// when-to-use per type. What a test asserts on beyond those two fields
/// builds the entries itself.
pub(crate) fn install_agent_types(app: &mut App, types: &[(&str, &str)]) {
    let entries: Vec<AgentEntry> = types
        .iter()
        .map(|(subagent_type, when_to_use)| agent_entry(subagent_type, when_to_use))
        .collect();
    app.sessions.current.capabilities.agent_types.entries = Some(entries);
}

/// The capabilities a fixture model advertises: a fixed window and output cap,
/// with an effort dialect and a fast tier the caller turns on or off.
pub(crate) fn model_caps(effort: bool, fast: bool) -> ModelDisplayCapabilities {
    ModelDisplayCapabilities {
        context_window: Some(ContextWindow {
            tokens: 1_000_000,
            source: ContextWindowSource::ModelCatalog,
        }),
        max_output_tokens: Some(32_000),
        effort: if effort {
            EffortCapability::Supported {
                levels: vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High],
            }
        } else {
            EffortCapability::Unsupported
        },
        fast: if fast {
            FastModeAvailability::Available
        } else {
            FastModeAvailability::Unavailable {
                reason: "no fast tier".into(),
            }
        },
    }
}

/// One catalog row: the id the provider sees, the name the pane prints, and
/// the capabilities it reports for it.
pub(crate) fn model_entry(
    id: &str,
    name: &str,
    caps: ModelDisplayCapabilities,
) -> ModelCatalogEntry {
    ModelCatalogEntry {
        id: id.into(),
        display_name: Some(name.into()),
        description: Some(format!("{name} description")),
        effort: None,
        capabilities: caps,
    }
}

/// A working App whose /model picker holds the given catalog with the draft
/// seeded from it, as if the host's query reply had just landed.
pub(crate) fn model_app(catalog: ModelCatalog) -> App {
    let mut app = working_app();
    app.sessions.current.capabilities.model.catalog = catalog;
    app.reseed_model_draft();
    app
}

/// A /model catalog over the given rows: the first row is the session's pick
/// and the default resolves to the built-in model. Tests that care about
/// another selection overwrite the fields they assert on.
pub(crate) fn model_catalog(entries: Vec<ModelCatalogEntry>) -> ModelCatalog {
    let head = entries.first().map(|entry| entry.id.clone());
    let default_id = houyicoder_config::DEFAULT_MODEL.to_string();
    ModelCatalog {
        selected: match &head {
            Some(id) => ModelChoice::Explicit { id: id.clone() },
            None => ModelChoice::Default,
        },
        applied: AppliedModel {
            id: head.unwrap_or_else(|| default_id.clone()),
            effort: None,
            speed: SpeedMode::Standard,
        },
        resolved_default: ResolvedModel {
            capabilities: model_caps(true, false),
            id: default_id,
        },
        effort_level: None,
        entries,
    }
}

pub(crate) enum TransportEvent {
    Frame(String),
    Dropped,
}

/// A negotiated transport probe that reports frame and shutdown events.
struct RecordingTransport {
    hello_sent: bool,
    events: Sender<TransportEvent>,
}

impl RecordingTransport {
    fn new(events: Sender<TransportEvent>) -> Self {
        Self {
            hello_sent: false,
            events,
        }
    }
}

impl Drop for RecordingTransport {
    fn drop(&mut self) {
        drop(self.events.send(TransportEvent::Dropped));
    }
}

impl Transport for RecordingTransport {
    fn send_frame(&mut self, frame: &str) -> PFut<'_, Result<(), ProtocolError>> {
        drop(self.events.send(TransportEvent::Frame(frame.to_string())));
        Box::pin(async { Ok(()) })
    }

    fn recv_frame(&mut self) -> PFut<'_, Result<Option<String>, ProtocolError>> {
        if !self.hello_sent {
            self.hello_sent = true;
            let hello = serde_json::to_string(&Hello::local()).expect("hello serializes");
            Box::pin(async move { Ok(Some(hello)) })
        } else {
            Box::pin(pending())
        }
    }
}

/// Build an App with an active negotiated test session.
pub(crate) fn live_app() -> App {
    live_session().0
}

/// An App over a real in-process server with a scripted provider, for the
/// behavior that needs the host's own answers (rule persistence). The runner
/// and the gate stay with the server task; the frontend holds only the client.
pub(crate) fn server_app() -> App {
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::text("ok"));
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let append_notify = Arc::new(Notify::new());
    let session = EngineSessionId::new();
    let runner = Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "you are a test agent".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    let (client, startup_warnings) = pair_server(
        runner,
        session,
        Arc::new(DefaultModeGate::new()),
        append_notify,
    );
    let (agent_tx, agent_rx) = mpsc::channel::<SessionMessage>();
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    build_app(
        SessionHandoff {
            client,
            agent_tx,
            agent_rx,
            session: SessionId(session.to_string()),
            model: "test-model".to_string(),
            trajectory_log: None,
            export_log: None,
            snapshot: None,
            session_catalog: None,
        },
        FrontendStartup {
            skip_login: false,
            startup_warnings,
            history_path: temp_dir()
                .join(format!("houyi-history-{}-{n}.jsonl", std::process::id())),
        },
    )
}

/// Pair a server and client around a runner over an in-process transport. The
/// runner and the permission gate stay with the server task.
pub(crate) fn pair_server(
    mut runner: Runner,
    session: EngineSessionId,
    gate: Arc<DefaultModeGate>,
    append_notify: Arc<Notify>,
) -> (Client, Vec<String>) {
    let (c2s_tx, c2s_rx) = futures::channel::mpsc::channel(16);
    let (s2c_tx, s2c_rx) = futures::channel::mpsc::channel(16);
    let event_sequencer = EventSequencer::new();
    event_sequencer.install_on(&mut runner);
    let startup_warnings = runner.drain_startup_warnings();
    let runner = Arc::new(runner);
    let server_io = FrameCarrier::new(s2c_tx, c2s_rx);
    let gate_dyn: Arc<dyn houyicoder_permission::ModeGate> = gate;
    let server = Server::new_with_event_sequencer(runner, session, gate_dyn, event_sequencer)
        .with_append_notify(append_notify);
    shared_runtime().spawn(async move {
        drop(server.serve(server_io).await);
    });
    let transport = InProcTransport::from_halves(c2s_tx, s2c_rx);
    (Client::new(Box::new(transport)), startup_warnings)
}

/// A handoff for the session-switch tests: a live connection with no runner
/// behind it, so a swap exercises the frontend's own commit path.
pub(crate) fn test_handoff() -> (SessionHandoff, FrontendStartup) {
    let (events_tx, _events_rx) = mpsc::channel();
    let client = Client::new(Box::new(RecordingTransport::new(events_tx)));
    let (agent_tx, agent_rx) = mpsc::channel::<SessionMessage>();
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    (
        SessionHandoff {
            client,
            agent_tx,
            agent_rx,
            session: SessionId(format!("test-session-{n}")),
            model: "test-model".to_string(),
            trajectory_log: None,
            export_log: None,
            snapshot: None,
            session_catalog: None,
        },
        FrontendStartup {
            skip_login: false,
            startup_warnings: Vec::new(),
            history_path: temp_dir().join(format!("houyi-history-{n}.jsonl")),
        },
    )
}

/// Wait for the connected transport to ship a request frame whose payload
/// matches the predicate, then return its envelope. Panics when the
/// transport drops or no matching request arrives within two seconds.
pub(crate) fn wait_for_request(
    events: &Receiver<TransportEvent>,
    want: impl Fn(&FrontendRequest) -> bool,
) -> RequestEnvelope {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(remaining) {
            Ok(TransportEvent::Frame(frame)) => {
                if let Ok(ClientFrame::Request(env)) = serde_json::from_str::<ClientFrame>(&frame)
                    && want(&env.payload)
                {
                    return env;
                }
            }
            Ok(TransportEvent::Dropped) => panic!("transport dropped before the matching request"),
            Err(_) => panic!("no matching request frame within 2s"),
        }
    }
}

/// Wait for the connected transport to send a notification under this
/// method, then return its params. Panics when the transport drops or none
/// arrives within two seconds.
pub(crate) fn wait_for_notification(
    events: &Receiver<TransportEvent>,
    method: &str,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(remaining) {
            Ok(TransportEvent::Frame(frame)) => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&frame)
                    && value.get("method").and_then(|m| m.as_str()) == Some(method)
                {
                    return value.get("params").cloned().unwrap_or_default();
                }
            }
            Ok(TransportEvent::Dropped) => panic!("transport dropped before the notification"),
            Err(_) => panic!("no notification under {method} within 2s"),
        }
    }
}

/// Build an App with an active negotiated test session, plus the transport
/// events it records, so tests can assert on the frames it shipped.
pub(crate) fn live_session() -> (App, Receiver<TransportEvent>) {
    let runtime = shared_runtime();
    let (events_tx, events_rx) = mpsc::channel();
    let client = Client::new(Box::new(RecordingTransport::new(events_tx)));
    let (agent_tx, agent_rx) = mpsc::channel::<SessionMessage>();
    let session = SessionConnection::spawn(client, agent_tx, agent_rx, &runtime);
    let mut app = working_app();
    app.sessions.current.connection = Some(session);
    (app, events_rx)
}

/// A transport whose handshake fails immediately: the driver exits and drops
/// the command receiver, so every later send is refused. This is the
/// connection-lost state — a session object that exists, a driver that does
/// not.
pub(crate) struct FailedHandshakeTransport;

impl Transport for FailedHandshakeTransport {
    fn send_frame(&mut self, _frame: &str) -> PFut<'_, Result<(), ProtocolError>> {
        Box::pin(async { Ok(()) })
    }
    fn recv_frame(&mut self) -> PFut<'_, Result<Option<String>, ProtocolError>> {
        Box::pin(async {
            Err(ProtocolError::new(
                ErrorCategory::Unavailable,
                "no server",
                false,
            ))
        })
    }
}

/// Attach a live recording connection to an existing test App, so send
/// paths succeed without rebuilding the App. Use this when a fixture built
/// its own state (catalog, queues, cards) must now take its connected
/// branch.
pub(crate) fn connect_session(app: &mut App) {
    let runtime = shared_runtime();
    let (events_tx, _events_rx) = mpsc::channel();
    let client = Client::new(Box::new(RecordingTransport::new(events_tx)));
    let (agent_tx, agent_rx) = channel::<SessionMessage>();
    let session = SessionConnection::spawn(client, agent_tx, agent_rx, &runtime);
    app.sessions.current.connection = Some(session);
}

/// An App whose driver exited on a failed handshake: the session object is
/// present, the connection is lost, and the ConnectionLost event has already
/// arrived. Send attempts are refused deterministically, so tests can drive
/// the send-failure branches without racing the scheduler.
pub(crate) fn dead_session_app() -> App {
    let runtime = shared_runtime();
    let client = Client::new(Box::new(FailedHandshakeTransport));
    let (agent_tx, agent_rx) = mpsc::channel::<SessionMessage>();
    let mut session = SessionConnection::spawn(client, agent_tx, agent_rx, &runtime);
    // Effect latch: the driver announces its own death; from this point the
    // send path is deterministically refused.
    let death = session
        .poll_startup(Duration::from_secs(5))
        .expect("the failed handshake reports ConnectionLost");
    assert!(
        matches!(
            death,
            SessionMessage::Connection(ConnectionEvent::Lost { .. })
        ),
        "expected ConnectionLost, got {death:?}"
    );
    let mut app = working_app();
    app.sessions.current.connection = Some(session);
    // Apply the real loss so the error line lands and the session state
    // reflects it — tests assert on both.
    app.handle_agent_message(death);
    app
}

#[test]
fn test_harness_sends_frames() {
    let (mut app, events) = live_session();
    app.tab_cycle_mode();
    loop {
        match events
            .recv_timeout(Duration::from_secs(1))
            .expect("transport event")
        {
            TransportEvent::Frame(frame) if frame.contains("PermissionCycleMode") => break,
            TransportEvent::Frame(_) => {}
            TransportEvent::Dropped => panic!("transport dropped before the request"),
        }
    }
}

#[test]
fn test_harness_stops_driver() {
    let (app, events) = live_session();
    drop(app);
    loop {
        match events
            .recv_timeout(Duration::from_secs(1))
            .expect("transport event")
        {
            TransportEvent::Dropped => break,
            TransportEvent::Frame(_) => {}
        }
    }
}

/// A key press with no modifiers.
pub(crate) fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// A character key press with no modifiers.
pub(crate) fn char_key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
}

/// A character key press holding Control.
pub(crate) fn ctrl_key(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

#[derive(Default, Clone)]
pub(crate) struct RecordingSink {
    batches: Arc<Mutex<Vec<Vec<u8>>>>,
    flushes: Arc<Mutex<usize>>,
}
impl RecordingSink {
    /// Every write call recorded so far, in order.
    pub(crate) fn batches(&self) -> Vec<Vec<u8>> {
        self.batches.lock().expect("batches").clone()
    }
    pub(crate) fn flushes(&self) -> usize {
        *self.flushes.lock().expect("flushes")
    }
}
impl Write for RecordingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.batches.lock().expect("batches").push(buf.to_vec());
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        *self.flushes.lock().expect("flushes") += 1;
        Ok(())
    }
}

/// Drive the two-level navigation grammar every list pane shares: Down and
/// Up move the list cursor, Enter opens the detail with its scroll hints,
/// Esc steps back to the list, and a second Esc closes the pane and clears
/// its rows.
pub(crate) fn assert_pane_navigation_grammar(
    app: &mut App,
    cursor: impl Fn(&App) -> usize,
    level: impl Fn(&App) -> usize,
    cleared: impl Fn(&App) -> bool,
    detail_hint: &str,
) {
    handle_working(app, key(KeyCode::Down));
    assert_eq!(cursor(app), 1, "Down moves the cursor");
    handle_working(app, key(KeyCode::Up));
    assert_eq!(cursor(app), 0, "Up moves it back");
    handle_working(app, key(KeyCode::Enter));
    assert_eq!(level(app), 1, "Enter opens the detail");
    let out = render_text(app, 80, 24);
    assert!(out.contains(detail_hint), "the detail's hints show: {out}");
    handle_working(app, key(KeyCode::Esc));
    assert_eq!(level(app), 0, "Esc returns to the list");
    assert!(
        !cleared(app),
        "the first Esc keeps the pane open with its rows"
    );
    handle_working(app, key(KeyCode::Esc));
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Transcript,
        "a second Esc closes the pane"
    );
    assert!(cleared(app), "closing resets the state");
}
