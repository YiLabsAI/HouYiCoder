//! The app module's own tests. A child of app, so use super::* reaches the
//! private items the inline test module reached before.
use super::*;

mod lifecycle;
mod todo_fold;

use crate::agent_message::fleet::FleetEntry;
use crate::agent_message::{ConnectionEvent, ServerResponse, SessionMessage};
use crate::app::handle_key;
use crate::composition::app;
use crate::composition::shared_runtime;
use crate::keys::filter::KeyFilter;
use crate::keys::handle_working;
use crate::records::TranscriptLine;
use crate::selection::RecordingClipboard;
use crate::session::{ConnectionStatus, EnqueueError, PollOutcome, SessionConnection};
use crate::state::{Pane, Screen, Stage, ViewportMode};
use crate::test_harness::{
    FailedHandshakeTransport, dead_session_app, live_session, render_buffer, render_text,
    wait_for_notification, wait_for_request,
};
use crate::todo_view::{TodoStatus, TodoView};
use crate::ui::selection::ClipboardWriter;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use houyicoder_client::Client;
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::memory::{MemoryToggleWhich, ToggleState};
use houyicoder_protocol::frontend::{FrontendRequest, LoginMode, SessionId, SlashCommand};
use houyicoder_protocol::lsp::{LspConfigScope, LspServerState, LspServerStatusView};
use houyicoder_protocol::mcp::{McpConfigScope, McpConnectionState, McpServerStatusView};
use ratatui::style::Color;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::thread::yield_now;
use std::time::Duration;
use std::time::Instant;

/// The draft a wide-glyph drag test types: two wide characters, a full-width
/// comma, a space, then the run a reader would drag. U+4FEE U+590D U+FF0C
/// occupy columns 0-5, so U+8DDF starts at column 7.
const WIDE_DRAFT: &str = "\u{4fee}\u{590d}\u{ff0c} \u{8ddf} cc-bck \u{5bf9}\u{6bd4}";

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn working_app() -> App {
    let mut app = app();
    app.ui.navigation.screen = Screen::Working;
    app
}

/// The text of the newest transcript system line.
fn last_system(app: &App) -> &str {
    match app
        .sessions
        .current
        .transcript
        .last()
        .expect("a line was pushed")
    {
        TranscriptLine::System(t) => t,
        other => panic!("expected a system line, got {other:?}"),
    }
}

/// A status-bar drag-select starts a status selection so the chrome text
/// (model/mode/context) can be copied for bug reports. Renders first so
/// the status rect + rows are published by the draw pass, then fires a
/// mouse-down in the status bar and asserts the status surface picked it
/// up (not the transcript or pane surface).
#[test]
fn test_status_bar_click_drags() {
    let mut app = working_app();
    drop(render_text(&app, 80, 24));
    let srect = app.ui.frame.layout.status_rect.get();
    assert!(srect.height > 0, "status rect published by the draw pass");
    let rows = app.ui.frame.layout.last_status_rows.borrow();
    assert!(
        !rows.is_empty(),
        "status rows captured from the frame buffer"
    );
    drop(rows);
    // A left-down inside the status bar routes to StatusRegion, not the
    // transcript surface.
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: srect.x,
            row: srect.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        app.ui.selection.status.is_dragging,
        "click in status bar starts a status drag"
    );
    assert!(
        !app.ui.selection.transcript.is_dragging,
        "transcript surface does not grab a status-bar click"
    );
}

/// Switching Working→Scroll→Focus must re-publish the status bar rows so a
/// drag in the current mode copies that mode's text, not stale text from
/// the prior frame. All three status bars sit at the bottom row (y=23 at
/// 24h), so their rects are identical — a rect-only assertion passes while
/// the clipboard holds the prior mode's text. This asserts the row TEXT
/// matches each mode's actual content (Scroll emits a SCROLL tag, Working
/// and Focus emit the progress chain), which is what copy reads. Regression
/// for the stale-rect hole: view::draw zeroes status_rect each frame and
/// each viewport re-publishes via stash_status_rows.
#[test]
fn test_status_rows_refresh() {
    let collect = |app: &App| -> String {
        app.ui
            .frame
            .layout
            .last_status_rows
            .borrow()
            .iter()
            .map(|(_, s)| s.as_str())
            .collect::<Vec<&str>>()
            .join("\n")
    };

    let mut app = working_app();
    drop(render_text(&app, 80, 24));
    let working_rows = collect(&app);
    assert!(
        working_rows.contains("design") || working_rows.contains("verify"),
        "Working status rows hold the progress text: {working_rows}"
    );
    assert!(
        !working_rows.contains("SCROLL"),
        "Working status rows must not carry the Scroll tag: {working_rows}"
    );

    // Scroll re-publishes its own status (line position + SCROLL tag),
    // so the rows must change to the right content, not just any change.
    app.ui.navigation.viewport = ViewportMode::Scroll;
    drop(render_text(&app, 80, 24));
    let scroll_rows = collect(&app);
    assert!(
        scroll_rows.contains("SCROLL"),
        "Scroll status rows must carry the SCROLL tag (stale rows = bug): {scroll_rows}"
    );
    assert!(
        app.ui.frame.layout.status_rect.get().height > 0,
        "Scroll re-publishes a status rect, not a stale zero"
    );

    // Focus re-publishes its own status (progress chain + input hint),
    // distinct from Scroll's tag.
    app.ui.navigation.viewport = ViewportMode::Focus;
    drop(render_text(&app, 80, 24));
    let focus_rows = collect(&app);
    assert_ne!(
        scroll_rows, focus_rows,
        "Focus status rows must differ from Scroll: {focus_rows}"
    );
    assert!(
        focus_rows.contains("design") || focus_rows.contains("verify"),
        "Focus status rows hold the progress text: {focus_rows}"
    );
    assert!(
        app.ui.frame.layout.status_rect.get().height > 0,
        "Focus re-publishes a status rect"
    );
}

/// A screen with no status bar (Console) must leave status_rect zeroed so
/// a stale rect from the prior Working frame cannot route a drag at empty
/// space. This is the discriminator for the view::draw zeroing at the top
/// of every frame — without it, 1131 tests stay green (the cross-viewport
/// test only covers re-publish, not the zero-when-absent path). Verified
/// red by removing the status_rect.set(0) line: Console render then leaves
/// the stale Working rect Rect{0,23,80,1}.
#[test]
fn test_status_rect_zeroed_offscreen() {
    let mut app = working_app();
    drop(render_text(&app, 80, 24));
    assert!(
        app.ui.frame.layout.status_rect.get().height > 0,
        "Working publishes a status rect"
    );
    // Switch to a screen that draws no status bar. view::draw zeroes
    // status_rect at the frame top; Console never re-publishes, so the
    // rect stays zero — a drag cannot target stale Working chrome.
    app.ui.navigation.screen = Screen::Console;
    drop(render_text(&app, 80, 24));
    assert_eq!(
        app.ui.frame.layout.status_rect.get().height,
        0,
        "Console must not keep a stale Working status rect"
    );
}

/// The transcript rect is the click target for drag-select. A screen that
/// draws no transcript must not keep the last Working frame's rect, or a
/// click lands on content the screen does not show. The rect is the
/// discriminator: before the frame-top reset, Console kept the Working
/// geometry and the click below started a transcript drag.
#[test]
fn test_transcript_rect_zeroed_offscreen() {
    let mut app = working_app();
    for i in 0..30 {
        app.system_line(format!("a transcript row {i}"));
    }
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.transcript_rect.get();
    assert!(rect.height > 0, "Working publishes a transcript rect");

    app.ui.navigation.screen = Screen::Console;
    drop(render_text(&app, 80, 24));
    assert_eq!(
        app.ui.frame.layout.transcript_rect.get().height,
        0,
        "Console must not keep a stale Working transcript rect"
    );

    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        !app.ui.selection.transcript.is_dragging,
        "a click at the old transcript coordinates must not start a drag on Console"
    );
}

/// The viewport variants publish different chrome, so a region a variant does
/// not draw has to be cleared by the same reset. Focus mode on the diff pane
/// renders no transcript, and used to inherit the Working frame's transcript
/// rect, so a click in the diff could start a transcript drag.
#[test]
fn test_stale_region_per_viewport() {
    let mut app = working_app();
    for i in 0..30 {
        app.system_line(format!("a transcript row {i}"));
    }
    drop(render_text(&app, 80, 24));
    assert!(
        app.ui.frame.layout.transcript_rect.get().height > 0,
        "Working publishes a transcript rect"
    );

    app.ui.navigation.viewport = ViewportMode::Focus;
    app.ui.navigation.pane = Pane::Diff;
    drop(render_text(&app, 80, 24));
    assert_eq!(
        app.ui.frame.layout.transcript_rect.get().height,
        0,
        "Focus on the diff pane draws no transcript rect"
    );
}

fn wheel(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn test_wheel_scrolls_in_place() {
    let mut app = working_app();
    for _ in 0..40 {
        app.system_line("a long line of transcript history");
    }
    assert_eq!(app.ui.navigation.viewport, ViewportMode::Working);
    assert!(app.whole_scroll().is_following_tail());
    // The wheel names the row it lands on from the rows a draw built, and a
    // frame precedes every input event in a running terminal.
    drop(render_text(&app, 80, 24));
    // Wheel up scrolls the transcript in place — it must NOT enter the
    // full-screen Scroll viewport (which would hide the input box).
    handle_mouse(&mut app, wheel(MouseEventKind::ScrollUp));
    assert_eq!(
        app.ui.navigation.viewport,
        ViewportMode::Working,
        "wheel must not enter fullscreen Scroll"
    );
    assert!(
        !app.whole_scroll().is_following_tail(),
        "wheel-up should detach from the tail"
    );
}

#[test]
fn test_slash_spec_starts_design() {
    let mut app = working_app();
    app.run_command(SlashCommand::Spec);
    assert_eq!(app.workflow.stage, Stage::Design);
    assert_eq!(app.ui.navigation.pane, Pane::Spec);
}

#[test]
fn test_slash_implement_opens_diff() {
    let mut app = working_app();
    app.run_command(SlashCommand::Implement);
    assert_eq!(app.workflow.stage, Stage::Implementing);
    assert_eq!(app.ui.navigation.pane, Pane::Diff);
    // /implement no longer raises the tool-approval popup; per-section
    // approval happens inline in the diff pane.
    assert!(app.approval().is_none());
}

#[test]
fn test_clear_resets_session() {
    let mut app = working_app();
    app.workflow.stage = Stage::Implementing;
    app.ui.navigation.pane = Pane::Diff;
    app.workflow.spec_ctx.step = "implementing".to_string();
    app.sessions.current.loaded_from_frame.set(0);
    app.sessions.current.todos.items.push(TodoView {
        content: "stale".into(),
        status: TodoStatus::Pending,
        active_form: None,
    });
    app.run_command(SlashCommand::Clear);
    assert_eq!(app.workflow.stage, Stage::Idle);
    assert_eq!(app.workflow.spec_ctx.step, "idle");
    assert_eq!(app.ui.navigation.pane, Pane::Transcript);
    assert_eq!(app.sessions.current.transcript.len(), 1);
    // The scrollback boundary names frames of the cleared log, so it returns to
    // the frame cap rather than holding the window the old session had loaded.
    assert_eq!(app.sessions.current.loaded_from_frame.get(), usize::MAX);
    // The clear drops the checklist with the rest of the session state.
    assert!(app.sessions.current.todos.items.is_empty());
}

#[test]
fn test_slash_exit_quits() {
    let mut app = working_app();
    app.run_command(SlashCommand::Exit);
    assert!(app.ui.quit);
}

#[test]
fn test_ctrl_c_idle_noop() {
    let mut app = working_app();
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    assert!(
        !app.ui.quit,
        "ctrl+C idle must not quit (interrupt, not exit)"
    );
}

/// Ctrl+C stops the direct shell command the status row displays, whether or
/// not a model run is active: the design binds cancel to that command as well
/// as to the run, so the key ends whichever work is under way.
#[test]
fn test_ctrl_c_cancels_shell() {
    let (mut app, _events) = live_session();
    app.sessions.current.shell.begin(RequestId(1));
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    assert!(
        app.sessions.current.shell.is_cancelling(),
        "the running command is asked to stop"
    );
}

#[test]
fn test_ctrl_d_twice_quits() {
    let mut app = working_app();
    let d = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
    handle_key(&mut app, d);
    assert!(!app.ui.quit, "a single ctrl+D must not quit");
    assert!(
        app.ui
            .notifications
            .current()
            .is_some_and(|n| n.key == "exit-confirm"),
        "the first ctrl+D shows the exit-confirm toast"
    );
    handle_key(&mut app, d);
    assert!(app.ui.quit, "a second ctrl+D within the window quits");
}

#[test]
fn test_q_empty_no_quit() {
    let mut app = working_app();
    handle_working(&mut app, key(KeyCode::Char('q')));
    assert!(!app.ui.quit, "q with empty input must not quit (it types)");
    assert_eq!(app.ui.input.editor.value(), "q");
}

/// An unknown /-prefix (not a known command) is a message to the model,
/// not an "unknown command" error — /-prefixed input goes
/// straight to the model when no command matches.
/// A typo like /nope and a path like /Users/... both flow the same way.
#[test]
fn test_unknown_slash_is_message() {
    let mut app = working_app();
    app.ui.input.editor.set("/nope".to_string());
    app.submit_input();
    let unknown = app
        .sessions
        .current
        .transcript
        .iter()
        .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("unknown command")));
    assert!(!unknown, "an unknown /-prefix must not error as a command");
    let echoed = app
        .sessions
        .current
        .transcript
        .iter()
        .any(|l| matches!(l, TranscriptLine::User(s) if s == "/nope"));
    assert!(echoed, "the unknown /-prefix must echo as a User message");
}

/// Every known slash command leaves a visible User turn before its response.
#[test]
fn test_command_echoes_user_turn() {
    let mut app = working_app();
    app.ui.input.editor.set("/debug".to_string());
    app.submit_input();
    let echoed = app
        .sessions
        .current
        .transcript
        .iter()
        .any(|l| matches!(l, TranscriptLine::User(s) if s == "/debug"));
    assert!(
        echoed,
        "/debug must echo as a User turn before its response"
    );
    assert!(
        matches!(app.sessions.current.transcript.last(), Some(TranscriptLine::System(s)) if s.contains("debug")),
        "the debug response should follow the echoed command"
    );
}

/// A leading-slash path (interior slash) is free text, not a command:
/// it must not error as "unknown command" and must echo as a User turn.
#[test]
fn test_slash_path_is_text() {
    let mut app = working_app();
    app.ui
        .input
        .editor
        .set("/home/you/sample-project".to_string());
    app.submit_input();
    let unknown = app
        .sessions
        .current
        .transcript
        .iter()
        .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("unknown command")));
    assert!(
        !unknown,
        "a leading-slash path must not be parsed as a command"
    );
    let echoed = app
        .sessions
        .current
        .transcript
        .iter()
        .any(|l| matches!(l, TranscriptLine::User(s) if s.contains("sample-project")));
    assert!(echoed, "the path must echo as a User turn");
}

/// The viewable scrollback is bounded: once it exceeds the cap the oldest
/// lines are evicted so per-frame render and search stay O(cap), not
/// O(total history). 4000 matches VIEWABLE_SCROLLBACK_CAP in
/// push_transcript_line.
#[test]
fn test_scrollback_evicts_oldest() {
    let mut app = working_app();
    for i in 0..(4000 + 5) {
        app.push_transcript_line(TranscriptLine::Agent(format!("line-{i}")));
    }
    assert_eq!(
        app.sessions.current.transcript.len(),
        4000,
        "viewable buffer must cap at the scrollback limit"
    );
    assert!(
        app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::Agent(s) if s == "line-4004")),
        "the newest line must be kept"
    );
    assert!(
        !app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::Agent(s) if s == "line-0")),
        "the oldest line must be evicted"
    );
}

#[test]
fn test_login_sso_via_dispatch() {
    let mut app = app();
    handle_key(&mut app, key(KeyCode::Char('1')));
    assert_eq!(app.ui.navigation.screen, Screen::Working);
    assert_eq!(app.ui.navigation.login_mode, Some(LoginMode::Sso));
}

/// A fleet with one running child, selected, for the kill tests.
fn running_fleet_app() -> App {
    let mut app = working_app();
    app.sessions
        .current
        .capabilities
        .fleet
        .entries
        .push(FleetEntry {
            agent_id: "c1".into(),
            subagent_type: "explore".into(),
            description: String::new(),
            turn: 1,
            tokens: 50,
            tool_uses: 0,
            last_activity: None,
            outcome: None,
            completed_at: None,
            started_at: None,
            backend: None,
            foreground: false,
        });
    // The action keys act only while the strip holds the keyboard, so a
    // fixture for those keys puts the cursor in the strip.
    app.ui.fleet.focus(0);
    app
}

/// 'K' (shift+k) two-press kills all running children: first press shows a
/// confirm toast, second within the window sends KillAllChildren.
#[test]
fn test_kill_all_two_press() {
    let mut app = running_fleet_app();
    let big_k = KeyEvent::new(KeyCode::Char('K'), KeyModifiers::SHIFT);
    handle_key(&mut app, big_k);
    assert!(
        app.ui
            .notifications
            .current()
            .is_some_and(|n| n.key == "kill-agents-confirm"),
        "first K shows the confirm toast"
    );
    handle_key(&mut app, big_k);
    assert!(
        app.ui
            .notifications
            .current()
            .is_none_or(|n| n.key != "kill-agents-confirm"),
        "second K clears the toast and sends the kill"
    );
}

/// 'k' (lowercase) on a selected running child is a single kill, not the
/// two-press kill-all path (no confirm toast).
#[test]
fn test_single_kill_selected() {
    let mut app = running_fleet_app();
    handle_key(&mut app, key(KeyCode::Char('k')));
    assert!(
        app.ui
            .notifications
            .current()
            .is_none_or(|n| n.key != "kill-agents-confirm"),
        "lowercase k is single kill, not kill-all"
    );
}

/// A single-kill keypress with running children but no selection falls
/// through to typing — the key must not be swallowed when no valid strip is
/// selected. This is the boundary the swallow bug hit (return outside the
/// selection check).
#[test]
fn test_single_kill_without_selection() {
    let mut app = running_fleet_app();
    app.ui.fleet.set_selected(None);
    handle_key(&mut app, key(KeyCode::Char('k')));
    assert!(
        !app.ui.input.editor.is_empty(),
        "k with no selection types, not swallowed"
    );
    assert!(
        app.ui.notifications.current().is_none(),
        "no toast when no selection"
    );
}

/// 'K' with no running children is a no-op.
#[test]
fn test_kill_all_no_running() {
    let mut app = working_app();
    let big_k = KeyEvent::new(KeyCode::Char('K'), KeyModifiers::SHIFT);
    handle_key(&mut app, big_k);
    assert!(
        app.ui.notifications.current().is_none(),
        "K with no running children shows no toast"
    );
}

/// /clear also ships a SessionReset under the current session id so the server
/// zeroes the same session the UI just reset locally.
#[test]
fn test_clear_ships_session_reset() {
    let (mut app, events) = live_session();
    let sid = app.sessions.current.identity.session_id.clone();
    app.run_command(SlashCommand::Clear);
    let req = wait_for_request(&events, |p| {
        matches!(p, FrontendRequest::SessionReset { .. })
    });
    assert_eq!(req.req_id.0, 0, "first request on a fresh session");
    match req.payload {
        FrontendRequest::SessionReset { session_id } => assert_eq!(session_id, sid),
        other => panic!("unexpected request: {other:?}"),
    }
}

/// /mcp opens the pane and ships the status query the pane waits on, so the
/// first reply lands in a pane that is already listening for it.
#[test]
fn test_mcp_command_ships_query() {
    let (mut app, events) = live_session();
    app.run_command(SlashCommand::Mcp);
    assert_eq!(app.ui.navigation.pane, Pane::Mcp, "the pane opens");
    let req = wait_for_request(&events, |p| matches!(p, FrontendRequest::McpStatusList));
    assert!(
        app.ui
            .mcp_pane
            .pending
            .as_ref()
            .is_some_and(|p| p.request == req.req_id),
        "the pane waits on the query it shipped"
    );
}

/// A reply that leaves a row settling makes the loop ask again on its tick,
/// so a handshake that finishes after the reply still reaches the pane.
#[test]
fn test_mcp_settling_polls() {
    let (mut app, events) = live_session();
    app.run_command(SlashCommand::Mcp);
    let req = wait_for_request(&events, |p| matches!(p, FrontendRequest::McpStatusList));
    app.handle_agent_message(SessionMessage::Response {
        request: req.req_id,
        response: ServerResponse::McpStatus {
            servers: vec![McpServerStatusView {
                name: "probe".into(),
                scope: McpConfigScope::User,
                state: McpConnectionState::Pending,
                server_version: None,
                tool_count: 0,
                resource_count: 0,
                has_instructions: false,
                recent_stderr: Vec::new(),
                detail: Default::default(),
            }],
        },
    });
    let now = Instant::now();
    assert!(
        !app.tick_mcp_refresh(now),
        "the follow-up waits out its interval"
    );
    let later = now + crate::mcp_pane_state::MCP_REFRESH_INTERVAL;
    assert!(app.tick_mcp_refresh(later), "the due tick asks again");
    wait_for_request(&events, |p| matches!(p, FrontendRequest::McpStatusList));
}

/// /lsp opens the pane and ships the status query the pane waits on, so the
/// first reply lands in a pane that is already listening for it.
#[test]
fn test_lsp_command_ships_query() {
    let (mut app, events) = live_session();
    app.run_command(SlashCommand::Lsp);
    assert_eq!(app.ui.navigation.pane, Pane::Lsp, "the pane opens");
    let req = wait_for_request(&events, |p| matches!(p, FrontendRequest::LspStatusList));
    assert!(
        app.ui
            .lsp_pane
            .pending
            .as_ref()
            .is_some_and(|p| p.request == req.req_id),
        "the pane waits on the query it shipped"
    );
}

/// A reply that leaves a row starting makes the loop ask again on its tick,
/// so a launch that finishes after the reply still reaches the pane.
#[test]
fn test_lsp_settling_polls() {
    let (mut app, events) = live_session();
    app.run_command(SlashCommand::Lsp);
    let req = wait_for_request(&events, |p| matches!(p, FrontendRequest::LspStatusList));
    app.handle_agent_message(SessionMessage::Response {
        request: req.req_id,
        response: ServerResponse::LspStatus {
            servers: vec![LspServerStatusView {
                name: "probe".into(),
                scope: LspConfigScope::User,
                state: LspServerState::Starting,
                locked: false,
                command_line: "rust-analyzer".into(),
                extensions: vec!["rs".into()],
                open_documents: 0,
                diagnostic_count: 0,
                recent_stderr: Vec::new(),
            }],
        },
    });
    let now = Instant::now();
    assert!(
        !app.tick_lsp_refresh(now),
        "the follow-up waits out its interval"
    );
    let later = now + crate::lsp_pane_state::LSP_REFRESH_INTERVAL;
    assert!(app.tick_lsp_refresh(later), "the due tick asks again");
    wait_for_request(&events, |p| matches!(p, FrontendRequest::LspStatusList));
}

/// When the request-id sequence is exhausted, each user command surfaces its
/// own precise "request ids exhausted" line (never the shared "not
/// connected"), and the auto refreshes share one connection-level notice:
/// the first round announces, later rounds stay quiet. The two states stay
/// distinct (#68).
#[test]
fn test_exhausted_commands_report() {
    let (mut app, _events) = live_session();
    app.sessions
        .current
        .connection
        .as_ref()
        .expect("connected session")
        .set_next_req_id(u64::MAX);

    // User commands surface a per-command line, never the shared "not connected".
    app.run_command(SlashCommand::Compact);
    assert_eq!(last_system(&app), "compact: request ids exhausted");
    app.run_debug("");
    assert_eq!(last_system(&app), "debug: request ids exhausted");
    app.run_memory_subcommand("forget some-key");
    assert_eq!(last_system(&app), "memory: request ids exhausted");
    app.commit_model_pick();
    assert_eq!(last_system(&app), "model: request ids exhausted");
    app.tab_cycle_mode();
    assert_eq!(last_system(&app), "permission: request ids exhausted");
    app.toggle_memory_setting(MemoryToggleWhich::Auto);
    assert_eq!(last_system(&app), "memory: request ids exhausted");

    // Auto refreshes share one connection-level notice: the first round
    // announces exactly one line, later rounds stay quiet.
    let before = app.sessions.current.transcript.len();
    app.run_command(SlashCommand::Agents);
    assert_eq!(app.sessions.current.transcript.len(), before + 1);
    assert_eq!(last_system(&app), "request ids exhausted");
    let after_first = app.sessions.current.transcript.len();
    app.run_command(SlashCommand::Model);
    app.run_command(SlashCommand::Context);
    app.run_command(SlashCommand::Tools);
    app.run_command(SlashCommand::Skills);
    app.run_command(SlashCommand::Hooks);
    app.run_command(SlashCommand::Memory);
    app.run_command(SlashCommand::Status);
    assert_eq!(
        app.sessions.current.transcript.len(),
        after_first,
        "later automatic refreshes do not repeat the notice"
    );
}

/// A /clear on an exhausted connection archives the session without
/// repeating the exhaustion notice: the SessionReset refresh is a second auto
/// path and the one-shot flag is already set.
#[test]
fn test_exhausted_clear_no_repeat() {
    let (mut app, _events) = live_session();
    app.sessions
        .current
        .connection
        .as_ref()
        .expect("connected session")
        .set_next_req_id(u64::MAX);
    app.run_command(SlashCommand::Agents);
    app.run_command(SlashCommand::Clear);
    // Clear archives the transcript, so check the whole post-clear transcript:
    // no exhaustion notice may appear anywhere, and the post-clear line is
    // the session-archived one.
    assert!(
        !app.sessions.current.transcript.iter().any(|line| matches!(
            line,
            TranscriptLine::System(t) if t.contains("request ids exhausted")
        )),
        "clear must not repeat the exhaustion notice"
    );
    match app
        .sessions
        .current
        .transcript
        .last()
        .expect("a line was pushed")
    {
        TranscriptLine::System(t) => assert!(
            t.contains("session archived"),
            "the post-clear line archives the session, got {t}"
        ),
        other => panic!("expected the post-clear system line, got {other:?}"),
    }
}

/// App::enqueue returns NotConnected when no active session exists, so a
/// caller distinguishes a missing session from a stopped driver.
#[test]
fn test_enqueue_not_connected() {
    let app = working_app();
    let err = app
        .enqueue(ClientCommand::AbortRun {
            session_id: SessionId::new("s"),
        })
        .unwrap_err();
    assert_eq!(err, EnqueueError::NotConnected);
}

/// App::enqueue returns Closed when the connection object still exists but
/// its command receiver has closed: the command never left this process.
#[test]
fn test_enqueue_closed() {
    let app = dead_session_app();
    let err = app
        .enqueue(ClientCommand::StatusQuery {
            req_id: RequestId(0),
        })
        .unwrap_err();
    assert_eq!(err, EnqueueError::Closed);
}

/// Enqueue Ok proves only local queue acceptance. The test does not infer
/// transport delivery or server execution from that result.
#[test]
fn test_enqueue_ok_local_queue() {
    let (app, _events) = live_session();
    assert!(
        app.enqueue(ClientCommand::StatusQuery {
            req_id: RequestId(0)
        })
        .is_ok(),
        "a live connection accepts the command into its local queue"
    );
}

/// The failure line maps each variant to the precise user-facing cause so
/// the not-connected and connection-lost states never fold together.
#[test]
fn test_enqueue_failure_line() {
    assert_eq!(
        App::enqueue_failure_line("run", EnqueueError::NotConnected),
        "run: not connected"
    );
    assert_eq!(
        App::enqueue_failure_line("run", EnqueueError::Closed),
        "run: connection lost"
    );
}

/// When the driver is gone, user commands each surface their own
/// connection-lost line, while auto refreshes stay silent: the
/// ConnectionLost event is the single visible notice. Every enqueue
/// failure is completed at its call site (#68).
#[test]
fn test_closed_commands_report_loss() {
    let mut app = dead_session_app();

    // User commands surface a per-command line, never a silent drop.
    app.run_command(SlashCommand::Compact);
    assert_eq!(last_system(&app), "compact: connection lost");
    app.run_debug("");
    assert_eq!(last_system(&app), "debug: connection lost");
    app.run_memory_subcommand("forget some-key");
    assert_eq!(
        last_system(&app),
        "couldn't forget some-key — connection lost"
    );
    app.commit_model_pick();
    assert_eq!(last_system(&app), "model: connection lost");
    app.tab_cycle_mode();
    assert_eq!(last_system(&app), "permission: connection lost");
    app.toggle_memory_setting(MemoryToggleWhich::Auto);
    assert_eq!(
        last_system(&app),
        "couldn't toggle auto-memory — connection lost"
    );

    // Auto refreshes never write a loss line: the driver's ConnectionLost
    // event is the single visible notice. The transcript stays unchanged
    // across every auto refresh even though each enqueue returns Closed.
    let before = app.sessions.current.transcript.len();
    app.run_command(SlashCommand::Agents);
    app.run_command(SlashCommand::Model);
    app.run_command(SlashCommand::Context);
    app.run_command(SlashCommand::Tools);
    app.run_command(SlashCommand::Skills);
    app.run_command(SlashCommand::Hooks);
    app.run_command(SlashCommand::Memory);
    app.run_command(SlashCommand::Status);
    assert_eq!(
        app.sessions.current.transcript.len(),
        before,
        "auto refreshes never write a connection-loss line"
    );
}

/// A /clear on a closed connection archives the session without repeating
/// the loss notice: auto paths never write a loss line, so the SessionReset
/// refresh adds nothing to the transcript.
#[test]
fn test_closed_clear_no_repeat() {
    let mut app = dead_session_app();
    app.run_command(SlashCommand::Agents);
    app.run_command(SlashCommand::Clear);
    // Auto paths never write a loss line (the ConnectionLost event is the
    // sole notice), so the whole post-clear transcript holds no loss line.
    assert!(
        !app.sessions.current.transcript.iter().any(|line| matches!(
            line,
            TranscriptLine::System(t) if t.contains("connection lost")
        )),
        "clear must not add a loss line"
    );
    match app
        .sessions
        .current
        .transcript
        .last()
        .expect("a line was pushed")
    {
        TranscriptLine::System(t) => assert!(
            t.contains("session archived"),
            "the post-clear line archives the session, got {t}"
        ),
        other => panic!("expected the post-clear system line, got {other:?}"),
    }
}

/// Auto refreshes never compete with the ConnectionLost event for the single
/// connection-loss notice. The fixture applies the driver's real death first
/// (one notice), so every later auto refresh and closed-channel observation
/// adds nothing.
#[test]
fn test_auto_refresh_silent() {
    let mut app = dead_session_app();
    // The fixture applied the real death: exactly one loss line landed and
    // the cause is the driver's specific message.
    assert_eq!(
        last_system(&app),
        "agent error: connect failed: no server",
        "the completed loss writes the run-completion error line"
    );
    let after_loss = app.sessions.current.transcript.len();
    assert!(matches!(
        app.connection_status(),
        ConnectionStatus::Lost(ref cause) if !cause.contains("driver stopped")
    ));
    // Later auto refreshes write nothing (enqueue returns Closed, the notice
    // was already completed by the death).
    app.run_command(SlashCommand::Agents);
    app.run_command(SlashCommand::Model);
    assert_eq!(
        app.sessions.current.transcript.len(),
        after_loss,
        "auto refreshes after the completed loss write no second line"
    );
    // The closed channel (a repeat observation) also stays quiet.
    app.poll_agent();
    assert_eq!(
        app.sessions.current.transcript.len(),
        after_loss,
        "a closed channel after the completed loss stays quiet"
    );
}

/// A fresh connection is Connecting until the Hello handshake succeeds. The
/// real driver event drives the transition: poll_startup blocks for the
/// driver's ConnectionReady, which the App applies to reach Ready. A repeat
/// confirmation is idempotent.
#[test]
fn test_connection_status_ready() {
    let (mut app, _events) = live_session();
    assert_eq!(
        app.sessions
            .current
            .connection
            .as_ref()
            .expect("session")
            .status(),
        &ConnectionStatus::Connecting,
        "before the handshake result the status is Connecting"
    );
    // Block for the driver's real ConnectionReady and apply it.
    let msg = app
        .sessions
        .current
        .connection
        .as_mut()
        .expect("session")
        .poll_startup(Duration::from_secs(5))
        .expect("the handshake result arrives");
    assert!(
        matches!(msg, SessionMessage::Connection(ConnectionEvent::Ready)),
        "the driver announces readiness, got {msg:?}"
    );
    app.handle_agent_message(msg);
    assert_eq!(
        app.connection_status(),
        ConnectionStatus::Ready,
        "the confirmed handshake marks the connection Ready"
    );
    // A repeat confirmation is idempotent: still Ready.
    app.handle_agent_message(SessionMessage::Connection(ConnectionEvent::Ready));
    assert_eq!(app.connection_status(), ConnectionStatus::Ready);
}

/// The handshake result states the terminal's focus to the host. A terminal
/// that never reports one is treated as watching, so the host never begins
/// the away timer and a summary of an idle session never appears.
#[test]
fn test_ready_reports_focus() {
    let (mut app, events) = live_session();
    app.ui.terminal_focused = false;
    app.handle_agent_message(SessionMessage::Connection(ConnectionEvent::Ready));
    let params = wait_for_notification(&events, "session/focus");
    assert_eq!(
        params.get("focused"),
        Some(&serde_json::json!(false)),
        "the handshake must state the focus the terminal actually has"
    );
}

/// A persisted auto-approve delay reaches the Config row and the countdown
/// only through a toggle-state reply. The handshake must ask for it once, so
/// reopening a session shows the saved value rather than the built-in default
/// until some other action happens to query it.
#[test]
fn test_ready_requests_toggle_state() {
    let (mut app, events) = live_session();
    app.handle_agent_message(SessionMessage::Connection(ConnectionEvent::Ready));
    let request = wait_for_request(&events, |payload| {
        matches!(payload, FrontendRequest::MemoryToggleState)
    });
    assert!(
        matches!(request.payload, FrontendRequest::MemoryToggleState),
        "the handshake asks the host for the persisted switches"
    );
}

/// The handshake's toggle reply must not seed a status snapshot. The status
/// cache is the "the host has reported" signal the startup drain and the
/// status bar key on, so a silent refresh before the first poll would dress
/// placeholder model and usage figures as live ones.
#[test]
fn test_toggle_reply_no_seed() {
    let (mut app, _events) = live_session();
    assert!(
        app.sessions
            .current
            .capabilities
            .status
            .status_cache
            .is_none(),
        "a fresh session has no status yet"
    );
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(99),
        response: ServerResponse::MemoryToggleState {
            state: ToggleState {
                auto_memory: true,
                auto_dream: true,
                recap: false,
                recap_idle_secs: 900,
                auto_approve_delay_secs: 12,
            },
        },
    });
    assert!(
        app.sessions
            .current
            .capabilities
            .status
            .status_cache
            .is_none(),
        "a toggle reply with no snapshot to update must not fabricate one"
    );
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .permission
            .auto_approve_delay_secs,
        12,
        "the delay still reaches the countdown from the reply"
    );
}

/// A focus change reaches the host as it happens. The host cancels an away
/// summary the moment a human looks again, so a report held back until the
/// next turn would let a summary of an abandoned session appear anyway.
#[test]
fn test_focus_change_reports_host() {
    let (mut app, events) = live_session();
    assert!(
        handle_event(&mut app, Event::FocusLost, &mut KeyFilter::default())
            .expect("focus loss handled")
    );
    let params = wait_for_notification(&events, "session/focus");
    assert_eq!(
        params.get("focused"),
        Some(&serde_json::json!(false)),
        "losing focus must tell the host this terminal is not watching"
    );
    assert!(
        handle_event(&mut app, Event::FocusGained, &mut KeyFilter::default())
            .expect("focus gain handled")
    );
    let params = wait_for_notification(&events, "session/focus");
    assert_eq!(
        params.get("focused"),
        Some(&serde_json::json!(true)),
        "regaining focus must tell the host to stop the away timer"
    );
}

/// A late ConnectionReady cannot revive a lost connection: the transition
/// only moves Connecting to Ready, so a confirmation that arrives after the
/// death announcement leaves the status Lost.
#[test]
fn test_late_ready_keeps_lost() {
    let mut app = dead_session_app();
    assert!(
        matches!(app.connection_status(), ConnectionStatus::Lost(_)),
        "the failed handshake leaves the connection Lost, got {:?}",
        app.connection_status()
    );
    app.handle_agent_message(SessionMessage::Connection(ConnectionEvent::Ready));
    assert!(
        matches!(app.connection_status(), ConnectionStatus::Lost(_)),
        "a late confirmation cannot revive a lost connection"
    );
}

/// The second loss observation neither overwrites the first cause nor
/// repeats the completion: the closed channel after an announced death
/// stays quiet and the specific cause survives.
#[test]
fn test_first_loss_cause_wins() {
    let mut app = dead_session_app();
    let after_death = app.sessions.current.transcript.len();
    // The closed channel (a second observation after the announced death)
    // must not overwrite the cause or write another line.
    app.poll_agent();
    assert_eq!(
        app.sessions.current.transcript.len(),
        after_death,
        "a closed channel after the announced death stays quiet"
    );
    match app.connection_status() {
        ConnectionStatus::Lost(cause) => assert!(
            !cause.contains("driver stopped"),
            "the first cause survives later observations, got {cause}"
        ),
        other => panic!("expected Lost, got {other:?}"),
    }
}

/// An app with no session reports Disconnected through the unified
/// fold, distinct from every live state.
#[test]
fn test_connection_status_disconnected() {
    let app = working_app();
    assert_eq!(
        app.connection_status(),
        ConnectionStatus::Disconnected,
        "the absent session reads as Disconnected"
    );
}

/// Poll distinguishes an empty channel from a closed one. A live driver's
/// quiet moment is Idle after its handshake message is consumed; a dead
/// driver's exhausted channel is Closed. Folding the two hid dead
/// connections behind a None.
#[test]
fn test_poll_closed_distinct() {
    let mut app = dead_session_app();
    // The fixture consumed the death announcement. The driver task still
    // holds the channel's sender for the few instructions between that
    // send and its exit, so poll may briefly read Empty before the sender
    // drops; wait for the drop instead of assuming it already happened.
    let connection = app.sessions.current.connection.as_mut().expect("session");
    let outcome = poll_until_closed(connection, Duration::from_secs(5));
    assert!(
        matches!(outcome, PollOutcome::Closed),
        "an exhausted channel reports Closed, not Idle: {outcome:?}"
    );
    // A live connection's quiet moment is Idle: block for the driver's real
    // ConnectionReady, then poll the quiet channel.
    let (mut live, _events) = live_session();
    let msg = live
        .sessions
        .current
        .connection
        .as_mut()
        .expect("session")
        .poll_startup(Duration::from_secs(5))
        .expect("the handshake result arrives");
    assert!(
        matches!(msg, SessionMessage::Connection(ConnectionEvent::Ready)),
        "the driver announces readiness, got {msg:?}"
    );
    let outcome = live
        .sessions
        .current
        .connection
        .as_mut()
        .expect("session")
        .poll();
    assert!(
        matches!(outcome, PollOutcome::Idle),
        "a live quiet channel reports Idle, not Closed: {outcome:?}"
    );
}

/// A closed channel with no prior death announcement settles the full loss
/// once: the run ends, pending marks sweep, one error line lands, and the
/// connection records the cause. This is the task-panic path, where the
/// announcement never arrived.
#[test]
fn test_closed_settles_loss() {
    let mut app = {
        let runtime = shared_runtime();
        let client = Client::new(Box::new(FailedHandshakeTransport));
        let (agent_tx, agent_rx) = channel();
        let session = SessionConnection::spawn(client, agent_tx, agent_rx, &runtime);
        let mut a = working_app();
        a.sessions.current.connection = Some(session);
        a
    };
    // Consume the death announcement WITHOUT applying it — the panic path
    // is the announcement being lost, leaving a closed channel whose status
    // is still Connecting. poll_startup blocks for the driver's death
    // message, so the arrival does not race the assertion.
    let death = app
        .sessions
        .current
        .connection
        .as_mut()
        .expect("session")
        .poll_startup(Duration::from_secs(5))
        .expect("the failed handshake reports the death");
    assert!(
        matches!(
            death,
            SessionMessage::Connection(ConnectionEvent::Lost { .. })
        ),
        "the death is readable but treated as lost, got {death:?}"
    );
    let before = app.sessions.current.transcript.len();
    // The driver sent the death and returned, but the runtime may not have
    // dropped the task's agent_tx yet — poll with a real deadline until the
    // channel closes, so a slow instrumented run does not race the drop.
    let complete = Instant::now() + Duration::from_secs(5);
    let mut first_changed = false;
    while Instant::now() < complete {
        if app.poll_agent() {
            first_changed = true;
            break;
        }
        sleep(Duration::from_millis(1));
    }
    assert!(
        first_changed,
        "the first closed observation marks state dirty"
    );
    assert_eq!(
        app.sessions.current.transcript.len(),
        before + 1,
        "the closed channel settles one visible loss line"
    );
    assert!(
        matches!(app.connection_status(), ConnectionStatus::Lost(_)),
        "the closed channel records the loss cause"
    );
    assert!(!app.agent_busy(), "the closed channel ends any active run");
    // A repeat poll stays quiet: no second settlement, no line, not dirty.
    let after_loss = app.sessions.current.transcript.len();
    let repeat_changed = app.poll_agent();
    assert!(
        !repeat_changed,
        "a repeat closed observation does not re-mark dirty"
    );
    assert_eq!(
        app.sessions.current.transcript.len(),
        after_loss,
        "a repeat closed observation does not complete again"
    );
}

/// Poll until the channel reports Closed, or fail after the bound. The
/// driver task drops its sender a few instructions after the death message,
/// so a poll right after the latch can still read Empty; waiting on that
/// drop is the effect, not a sleep.
fn poll_until_closed(connection: &mut SessionConnection, bound: Duration) -> PollOutcome {
    let start = Instant::now();
    loop {
        let outcome = connection.poll();
        if !matches!(outcome, PollOutcome::Idle) {
            return outcome;
        }
        assert!(
            start.elapsed() < bound,
            "the driver's sender did not drop within the bound"
        );
        yield_now();
    }
}

/// The checklist's summary row is a fold affordance, so a click on it opens the
/// list the same way a click on any other collapsed block opens that block. A
/// footer that says rows are hidden, with no gesture that shows them, tells the
/// reader something they cannot act on.
#[test]
fn test_click_summary_opens() {
    let mut app = working_app();
    app.sessions.current.todos.items = (0..6)
        .map(|i| TodoView {
            content: format!("task {i}"),
            active_form: None,
            status: TodoStatus::Pending,
        })
        .collect();
    drop(render_text(&app, 80, 24));
    assert!(!app.sessions.current.todos.expanded);

    let target = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("hidden:"))
        .expect("the summary row is on screen");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y + target as u16,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse(&mut app, down);
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        },
    );
    assert!(
        app.sessions.current.todos.expanded,
        "a click on the summary shows the hidden rows"
    );
}

/// A termination signal cancels the run in flight so the lease release that
/// follows does not wait for a turn nobody is watching. An idle app has no
/// run to cancel, so the call is a no-op rather than a recorded cancellation
/// for work that never started.
#[test]
fn test_stop_for_signal() {
    let mut idle = working_app();
    assert!(!idle.agent_busy(), "the fixture starts idle");
    idle.stop_for_signal();
    assert!(!idle.agent_busy(), "an idle app stays idle");

    let (mut running, _events) = live_session();
    running.start_run_for_test(0);
    assert!(running.agent_busy(), "the run is in flight");
    running.stop_for_signal();
    assert!(
        running.sessions.current.run.is_cancelling(),
        "the run is asked to stop"
    );
}

/// A signal ends the process, not the session, so the loop hands no resume
/// target up: a session switch started after the signal would outlive the
/// stop that was meant to end it.
#[test]
fn test_exit_target_on_signal() {
    let (mut app, _events) = live_session();
    let signal = crate::termination::TerminationWatch::for_test(true);
    assert_eq!(
        app.exit_target(&signal),
        None,
        "a signal hands no resume target up"
    );

    // A normal quit still hands up what the queue holds, because the caller
    // may have to rebuild the session outside this loop.
    let quiet = crate::termination::TerminationWatch::for_test(false);
    assert_eq!(
        app.exit_target(&quiet),
        None,
        "an empty queue hands up nothing"
    );
}

/// A keyboard collapse of an expanded block whose head sits above the
/// viewport brings that head back to the viewport top, the same place a
/// mouse click on the block leaves it.
#[test]
fn test_chord_collapse_reanchors() {
    let mut app = working_app();
    let summary = (0..40)
        .map(|i| format!("digest line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.sessions.current.transcript = vec![TranscriptLine::Compaction {
        key: "cp-anchor".into(),
        stats: "900 -> 120 tokens".into(),
        duration_ms: None,
        summary,
    }]
    .into();
    app.ui.transcript_view.toggle_fold("cp-anchor".into());
    app.bump_transcript_version();
    drop(render_text(&app, 80, 12));
    let top_before = app.active_scroll().top_offset();
    assert!(top_before > 0, "fixture taller than the viewport");
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    );
    drop(render_text(&app, 80, 12));
    let first = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .first()
        .map(|(_, text)| text.clone())
        .expect("a visible row");
    assert!(
        first.contains("Context compacted"),
        "the collapsed head returns to the viewport top, got {first:?}"
    );
}

/// A click that opens the checklist must leave the chord able to close it.
/// The click parks the selection anchor on the row it hit; if the chord then
/// reads that anchor and finds a row the expanded list no longer offers, it
/// consumes nothing and the list cannot be folded back.
#[test]
fn test_click_then_chord() {
    let mut app = working_app();
    app.sessions.current.todos.items = (0..6)
        .map(|i| TodoView {
            content: format!("task {i}"),
            active_form: None,
            status: TodoStatus::Pending,
        })
        .collect();
    drop(render_text(&app, 80, 24));
    let target = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("hidden:"))
        .expect("the summary row is on screen");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y + target as u16,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse(&mut app, down);
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        },
    );
    assert!(app.sessions.current.todos.expanded, "the click opened it");

    drop(render_text(&app, 80, 24));
    handle_key(
        &mut app,
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        ),
    );
    assert!(
        !app.sessions.current.todos.expanded,
        "the chord closes what the click opened"
    );
}

/// The header row is the one row that is on screen both while the list is
/// collapsed and while it is expanded, so it is the row a reader reaches for
/// to close it again. A click on it must fold the list, exactly as a click on
/// the hidden-summary row opens it.
#[test]
fn test_click_header_folds() {
    let mut app = working_app();
    app.sessions.current.todos.items = (0..6)
        .map(|i| TodoView {
            content: format!("task {i}"),
            active_form: None,
            status: TodoStatus::Pending,
        })
        .collect();
    app.sessions.current.todos.expanded = true;
    drop(render_text(&app, 80, 24));
    let header = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("Checklist ("))
        .expect("the header row is on screen");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y + header as u16,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse(&mut app, down);
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        },
    );
    assert!(
        !app.sessions.current.todos.expanded,
        "a click on the header folds the list"
    );
}

/// Ctrl+C with no selection writes nothing to the clipboard. The positive
/// case lives beside the selection machinery (a held transcript selection is
/// copied by the same key), so what this covers is the other side: an
/// unselected press must not fall back to copying the whole draft, which
/// would overwrite whatever the user already had there.
#[test]
fn test_ctrl_c_unselected_noop() {
    let mut app = working_app();
    let clipboard = Arc::new(RecordingClipboard {
        captured: Arc::new(Mutex::new(Vec::new())),
    });
    app.ui.clipboard = Arc::clone(&clipboard) as Arc<dyn crate::selection::ClipboardWriter>;
    app.ui.input.editor.set("draft content".to_string());
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    let captured = clipboard.captured.lock().unwrap();
    assert!(
        captured.is_empty(),
        "an unselected press copies nothing: {captured:?}"
    );
}

/// A press in the composer places the caret where the pointer landed.
#[test]
fn test_click_places_composer_caret() {
    let mut app = working_app();
    app.ui.input.editor.set("hello world".to_string());
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.input_rect.get();
    assert!(rect.width > 0, "the draw published the composer: {rect:?}");
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 5,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert_eq!(
        app.ui.input.editor.cursor(),
        5,
        "the caret follows the click"
    );
}

/// A drag over the draft selects it and copies the text, not the prompt glyph.
#[test]
fn test_drag_copies_composer_draft() {
    let mut app = working_app();
    app.ui.input.editor.set("hello world".to_string());
    let clipboard = Arc::new(RecordingClipboard {
        captured: Arc::new(Mutex::new(Vec::new())),
    });
    app.ui.clipboard = Arc::clone(&clipboard) as Arc<dyn crate::selection::ClipboardWriter>;
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.input_rect.get();
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let column = match kind {
            MouseEventKind::Down(_) => rect.x,
            // Past the last character, which is how a drag to the end of a
            // line reads: everything on it.
            _ => rect.x + 11,
        };
        handle_mouse(
            &mut app,
            MouseEvent {
                kind,
                column,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            },
        );
    }
    let got = clipboard.captured.lock().expect("captured").clone();
    assert_eq!(got.len(), 1, "one copy on release: {got:?}");
    assert_eq!(
        got[0], "hello world",
        "the copy is exactly the dragged draft, with no extra column"
    );
    assert!(
        !got[0].contains('\u{276f}'),
        "the prompt glyph is not part of the selection: {got:?}"
    );
    assert!(
        app.ui.selection.input.has_selection(),
        "the composer keeps its highlight after the release"
    );
}

/// A drag that starts on a wide character must copy from that character and
/// highlight from that column. The composer used to subtract the rect origin
/// twice, so the highlight moved left by two columns and the copy by four,
/// which pulled in the full-width comma ahead of the dragged run.
#[test]
fn test_composer_drag_wide_glyph() {
    let mut app = working_app();
    app.ui.input.editor.set(WIDE_DRAFT.to_string());
    let clipboard = Arc::new(RecordingClipboard {
        captured: Arc::new(Mutex::new(Vec::new())),
    });
    app.ui.clipboard = Arc::clone(&clipboard) as Arc<dyn ClipboardWriter>;
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.input_rect.get();
    let start = rect.x + 7;
    let end = rect.x + 20;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let column = if matches!(kind, MouseEventKind::Down(_)) {
            start
        } else {
            end
        };
        handle_mouse(
            &mut app,
            MouseEvent {
                kind,
                column,
                row: rect.y,
                modifiers: KeyModifiers::NONE,
            },
        );
    }
    let got = clipboard.captured.lock().expect("captured").clone();
    assert_eq!(got.len(), 1, "one copy on release: {got:?}");
    assert!(
        got[0].starts_with('\u{8ddf}'),
        "the copy starts at the dragged character, not before it: {got:?}"
    );
    assert!(
        !got[0].contains('\u{ff0c}'),
        "the unselected full-width comma must not be copied: {got:?}"
    );
    let buf = render_buffer(&app, 80, 24);
    let sel_bg = Color::Indexed(24);
    let first = buf.cell((start, rect.y)).expect("first dragged cell");
    assert_eq!(
        first.bg, sel_bg,
        "the highlight starts on the first dragged column"
    );
    let behind = buf
        .cell((start - 1, rect.y))
        .expect("the cell before the drag");
    assert_ne!(
        behind.bg, sel_bg,
        "the space before the first dragged character stays unhighlighted"
    );
}

/// Typing after a selection drops the highlight: the text it named is gone.
#[test]
fn test_typing_clears_composer_selection() {
    let mut app = working_app();
    app.ui.input.editor.set("hello".to_string());
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.input_rect.get();
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: rect.x + 4,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        app.ui.selection.input.has_selection(),
        "a range was dragged"
    );
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
    );
    assert!(
        !app.ui.selection.input.has_selection(),
        "a keystroke drops the highlight"
    );
}

/// A composer drag whose release never arrived closes on the next motion, so a
/// stale range cannot extend into later frames.
#[test]
fn test_composer_drag_motion_closes() {
    let mut app = working_app();
    app.ui.input.editor.set("hello".to_string());
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.input_rect.get();
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        app.ui.selection.input.is_dragging,
        "the press started a drag"
    );
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        !app.ui.selection.input.is_dragging,
        "motion without a button closes the drag"
    );
}

/// A pointer that only moves over an idle window changes nothing on screen.
/// The terminal reports motion per cell, so a redraw per report would repaint
/// the transcript at the frame cap while the user is not acting.
#[test]
fn test_mouse_move_keeps_view() {
    let mut app = working_app();
    drop(render_text(&app, 80, 24));
    let moved = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 10,
        row: 3,
        modifiers: KeyModifiers::NONE,
    });
    let changed = handle_event(&mut app, moved, &mut KeyFilter::default()).expect("the event runs");
    assert!(
        !changed,
        "motion with nothing dragging must not ask for a frame"
    );
}

/// A drag that repeats the cell the last report landed on moves no end of the
/// selection. A frame for it would rebuild the layout for no change.
#[test]
fn test_repeated_drag_keeps_view() {
    let mut app = working_app();
    app.ui.input.editor.set("hello world".to_string());
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.input_rect.get();
    let press = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse(&mut app, press);
    assert!(
        app.ui.selection.input.is_dragging,
        "the press started a drag"
    );

    let repeat = MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: rect.x,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(
        !handle_mouse(&mut app, repeat),
        "a drag that repeats the last cell moves nothing"
    );

    let forward = MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: rect.x + 4,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(
        handle_mouse(&mut app, forward),
        "a drag to a new cell extends the selection"
    );
}

/// A wheel step at the top of the transcript has nowhere to scroll, so it
/// must not ask for a frame either.
#[test]
fn test_wheel_at_top_stays() {
    let mut app = working_app();
    drop(render_text(&app, 80, 24));
    let wheel = MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    };
    assert!(
        !handle_mouse(&mut app, wheel),
        "a wheel with no room to scroll changes nothing"
    );
    // A left-down the terminal never released leaves a one-cell selection;
    // erasing it is a change even though the view cannot scroll.
    app.ui.selection.transcript.start(5, 0);
    assert!(
        handle_mouse(&mut app, wheel),
        "erasing the stale click is a change the frame has to show"
    );
}

/// Ctrl+C copies whichever surface holds a selection, not the draft.
#[test]
fn test_copy_active_selection_targets() {
    let mut app = working_app();
    let clipboard = Arc::new(RecordingClipboard {
        captured: Arc::new(Mutex::new(Vec::new())),
    });
    app.ui.clipboard = Arc::clone(&clipboard) as Arc<dyn crate::selection::ClipboardWriter>;
    app.ui.input.editor.set("draft".to_string());

    app.ui.selection.status.start(0, 0);
    app.ui.selection.status.update(2, 0);
    assert!(app.copy_active_selection(), "a status selection is copied");
    assert!(
        !clipboard
            .captured
            .lock()
            .expect("captured")
            .iter()
            .any(|t| t == "draft"),
        "the draft is not the target"
    );

    app.ui.selection.clear();
    app.ui.selection.approval.start(0, 0);
    app.ui.selection.approval.update(2, 0);
    assert!(
        app.copy_active_selection(),
        "an approval selection is copied"
    );

    app.ui.selection.clear();
    assert!(!app.copy_active_selection(), "no selection copies nothing");
}

/// A click on the second row of a wrapped draft lands at the start of that
/// row. The row only exists at the width the draft actually wraps at, so a
/// click mapped through the terminal width instead would clamp to the end of
/// the single row it thought the draft had.
#[test]
fn test_click_wrapped_row() {
    let mut app = working_app();
    // Four columns narrower than the terminal: a draft this long wraps to two
    // rows at the composer's width and stays on one at the terminal's.
    let draft = "x".repeat(40);
    app.ui.input.editor.set(draft.clone());
    drop(render_text(&app, 40, 24));
    let rect = app.ui.frame.layout.input_rect.get();
    assert!(rect.height >= 2, "the box grew to hold two rows: {rect:?}");
    assert_eq!(rect.width as usize, 36, "the published width wraps");
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y + 1,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert_eq!(
        app.ui.input.editor.cursor(),
        rect.width as usize,
        "the caret sits at the start of the second row"
    );

    // The margin past the text area is not the composer. A rect published two
    // columns wider than the draft wraps at would swallow this press and move
    // the caret to a column no row has.
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + rect.width,
            row: rect.y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert_eq!(
        app.ui.input.editor.cursor(),
        rect.width as usize,
        "a press in the right margin leaves the caret alone"
    );
}
