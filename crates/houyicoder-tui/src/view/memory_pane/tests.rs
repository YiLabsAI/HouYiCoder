//! Memory pane list, detail, filtering, controls, and command tests.

#![cfg(test)]

use std::sync::mpsc::channel;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use houyicoder_async::PFut;
use houyicoder_client::Transport;
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::frontend::memory::{
    MemoryDetail, MemorySummaryEntry, MemoryToggleWhich, ToggleState,
};
use houyicoder_protocol::frontend::run::RunError;
use houyicoder_protocol::frontend::{FrontendRequest, SlashCommand};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};

use crate::agent_message::{ConnectionEvent, ServerResponse, SessionMessage};
use crate::composition;
use crate::keys::handle_working;
use crate::records::TranscriptLine;
use crate::session::SessionConnection;
use crate::session::capabilities::MemoryAction;
use crate::state::Screen;
use crate::state::enums::MemoryScopeTab;
use crate::state::{App, Pane};
use crate::test_harness::{live_session, render_buffer, render_text, wait_for_request};
use crate::view::line_wrap::max_scroll_offset;
use crate::view::navigation::{KeyLabel, key_text};
use houyicoder_client::Client;
use houyicoder_platform::desktop::glyphs::{GlyphSet, detect_glyph_set};
use ratatui::text::Line;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tokio::runtime::Builder;

fn working() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app
}

fn render(app: &App) -> String {
    render_text(app, 100, 28)
}

/// List movement stays aligned with the filtered row selected on screen.
#[test]
fn test_memory_cursor_moves() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    // Cursor starts on row 0 (build-gate).
    let cursor = detect_glyph_set()
        .picker_cursor()
        .chars()
        .next()
        .unwrap_or_default();
    let first = render(&app);
    assert!(first.contains(cursor), "cursor marker present");
    // Down to row 1 (comment-style).
    app.move_memory_cursor(1);
    let second = render(&app);
    assert!(
        second.contains(&format!(
            "{}scope: user",
            detect_glyph_set().picker_cursor()
        )),
        "cursor on comment-style:\n{second}"
    );
    assert!(
        second.contains("comment-style"),
        "row key follows the cursor marker:\n{second}"
    );
    // Up back to row 0.
    app.move_memory_cursor(-1);
    assert_eq!(app.ui.panes.memory.cursor(), 0, "cursor returns to 0");
    // Clamp: past the last row stays at the last.
    app.move_memory_cursor(100);
    assert_eq!(
        app.ui.panes.memory.cursor(),
        2,
        "cursor clamps to last row under All (3 entries)"
    );
    // Scope cycle resets the cursor to 0 (the filtered list changed).
    app.cycle_memory_scope();
    assert_eq!(app.ui.panes.memory.cursor(), 0, "scope cycle resets cursor");
}

/// Forget actions report the disconnected state.
#[test]
fn test_memory_forget_disconnected() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.move_memory_cursor(1);
    app.forget_memory_at_cursor();
    let d_out = render(&app);
    assert!(
        d_out.contains("not connected"),
        "d action reports not connected"
    );
    // Command form: /memory forget <key>.
    app.run_tui_local_command("memory forget build-gate");
    let cmd_out = render(&app);
    assert!(
        cmd_out.contains("not connected"),
        "command reports not connected"
    );
}

/// A refreshed MemoryList (the reply a forget / rescan sends) repopulates the
/// pane entries + resets the cursor so it never points past the new list.
#[test]
fn test_list_result_resets_cursor() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.ui.panes.memory.set_cursor(5);
    let transcript_len = app.sessions.current.transcript.len();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(1),
        response: ServerResponse::MemoryList {
            entries: vec![MemorySummaryEntry {
                key: "fresh-gate".into(),
                description: "re-seeded".into(),
                source: "project".into(),
                scope: "project".into(),
                mtime_secs: now,
                archived: false,
            }],
        },
    });
    assert_eq!(app.ui.panes.memory.cursor(), 0, "cursor reset on refresh");
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .entries
            .iter()
            .any(|m| m.topic == "fresh-gate")
    );
    assert!(render(&app).contains("source: project · age: now"));
    assert_eq!(app.sessions.current.transcript.len(), transcript_len);
    assert_eq!(app.ui.navigation.pane, Pane::Memory);
}

/// Pane navigation and actions route to the selected memory.
#[test]
fn test_memory_pane_keys_route() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    assert_eq!(app.ui.panes.memory.cursor(), 0);
    handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.memory.cursor(), 1, "Down moves cursor");
    handle_working(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.memory.cursor(), 0, "Up moves cursor back");
    handle_working(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.memory.scope(), MemoryScopeTab::User);
    handle_working(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.memory.scope(), MemoryScopeTab::All);
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
    );
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
    );
    // d fires the forget action (a disconnected app reports not connected).
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
    );
    let out = render(&app);
    assert!(out.contains("not connected"), "d fires forget action");
}

#[test]
fn test_detail_soft_wrap_max() {
    let body = vec![Line::from("x".repeat(25))];
    assert_eq!(max_scroll_offset(&body, 10, 2), 1);
}

#[test]
fn test_memory_detail_inline() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    let transcript_len = app.sessions.current.transcript.len();
    let req_id = RequestId(7);
    app.ui.panes.memory.request_detail(req_id, "newest".into());
    app.handle_agent_message(SessionMessage::Response {
        request: req_id,
        response: ServerResponse::MemoryShow {
            entry: Some(MemoryDetail {
                key: "newest".into(),
                content: format!(
                    "full memory body\n{}",
                    (0..40)
                        .map(|index| format!("detail line {index}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                source: "feedback".into(),
                description: "full memory body".into(),
                mtime_secs: 1,
            }),
        },
    });

    let detail = render(&app);
    assert!(detail.contains("newest"));
    assert_eq!(detail.matches("full memory body").count(), 1);
    assert!(detail.contains("detail line 0"));
    assert!(detail.contains("source: feedback · updated:"));
    assert!(detail.contains("Esc back"));
    assert_eq!(app.sessions.current.transcript.len(), transcript_len);
    handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.memory.detail_offset(), Some(1));
    let scrolled = render(&app);
    assert!(
        scrolled.contains("source: feedback · updated:"),
        "identity metadata stays fixed while the body scrolls:\n{scrolled}"
    );
    assert!(
        !scrolled.contains("full memory body") && scrolled.contains("detail line 0"),
        "the body, not the metadata header, advances by one row:\n{scrolled}"
    );
    for _ in 0..100 {
        handle_working(
            &mut app,
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
        );
    }
    let bottom = app.ui.panes.memory.detail_offset().expect("detail open");
    handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.memory.detail_offset(), Some(bottom));

    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.ui.panes.memory.detail().is_none());
    assert_eq!(app.ui.navigation.pane, Pane::Memory);
}

#[test]
fn test_stale_detail_ignored() {
    let mut app = working();
    app.ui.navigation.pane = Pane::Memory;
    app.ui
        .panes
        .memory
        .request_detail(RequestId(1), "old".into());
    app.ui
        .panes
        .memory
        .request_detail(RequestId(2), "new".into());
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(1),
        response: ServerResponse::MemoryShow {
            entry: Some(MemoryDetail {
                key: "old".into(),
                content: "stale".into(),
                source: "user".into(),
                description: String::new(),
                mtime_secs: 0,
            }),
        },
    });
    assert_eq!(app.ui.panes.memory.pending_key(), Some("new"));
    assert!(!render(&app).contains("stale"));
}

/// /memory search <term> narrows the list to entries whose key or description
/// match (composed with the scope tab). Esc clears the filter. The stub seeds
/// build-gate / comment-style / spec-driven — "build" matches only build-gate.
#[test]
fn test_memory_search_narrows_clears() {
    let mut app = working();
    app.run_tui_local_command("memory search build");
    let narrowed = render(&app);
    assert!(
        narrowed.contains("1 memory"),
        "search narrows to one:\n{narrowed}"
    );
    assert!(narrowed.contains("search: [build]"), "search query shown");
    assert!(narrowed.contains("build-gate"), "matching entry shows");
    assert!(!narrowed.contains("comment-style"), "non-match hidden");
    // Esc clears the filter, back to the full set.
    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let cleared = render(&app);
    assert!(cleared.contains("3 memories"), "Esc restores full list");
    assert!(!cleared.contains("search: ["), "search row gone after Esc");
}

/// Enter requests detail for the selected row.
#[test]
fn test_enter_shows_no_carrier() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let out = render(&app);
    assert!(out.contains("not connected"), "enter fires show action");
}

#[test]
fn test_memory_pane_renders_rows() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    let on = render(&app);
    assert_eq!(app.ui.navigation.pane, Pane::Memory);
    // The toggle glyph comes from the detected grade; both grades render a
    // filled marker for on and an empty marker for off.
    let on_marker = if GlyphSet::Rich == detect_glyph_set() {
        "◉"
    } else {
        "[x]"
    };
    let off_marker = if GlyphSet::Rich == detect_glyph_set() {
        "◌"
    } else {
        "[ ]"
    };
    assert!(
        on.contains(&format!("a toggle {on_marker} auto-memory"))
            && on.contains(&format!("c toggle {on_marker} auto-dream")),
        "each toggle key must name its target"
    );
    assert!(
        on.contains("3 memories · newest first"),
        "one compact summary row should own count and ordering:\n{on}"
    );
    assert!(
        !on.contains("user / 17 project / 12 auto"),
        "scope distribution must not duplicate the tab navigation:\n{on}"
    );
    // Both switches default on: the status row renders filled glyphs.
    assert!(
        on.contains(&format!("{on_marker} auto-memory")),
        "on renders the filled marker:\n{on}"
    );
    assert!(
        on.contains(&format!("{on_marker} auto-dream")),
        "on renders the filled marker:\n{on}"
    );
    app.sessions
        .current
        .capabilities
        .memory
        .set_toggles(ToggleState {
            auto_memory: false,
            auto_dream: false,
            recap: false,
            recap_idle_secs: 300,
            auto_approve_delay_secs: 5,
        });
    let off = render(&app);
    assert!(
        off.contains(&format!("{off_marker} auto-memory")),
        "off renders the empty marker:\n{off}"
    );
    assert!(
        off.contains(&format!("{off_marker} auto-dream")),
        "off renders the empty marker:\n{off}"
    );
    assert!(
        off.contains(&format!("a toggle {off_marker} auto-memory"))
            && off.contains(&format!("c toggle {off_marker} auto-dream")),
        "toggle actions stay mapped when the state flips"
    );
}

/// The header color contract per cell: on renders the filled marker in
/// Cyan+BOLD, off renders the empty marker in DarkGray, pending renders the
/// dotted marker in Cyan. The whole item carries the style, glyph and label
/// alike, so a refactor cannot silently drop the coloring half.
#[test]
fn test_header_status_row_styles() {
    /// The style of the cell where needle starts, scanning rows top-down.
    fn style_at(buf: &Buffer, needle: &str) -> Style {
        for y in 0..buf.area.height {
            let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            if let Some(idx) = row.find(needle) {
                let x = row[..idx].chars().count() as u16;
                return buf[(x, y)].style();
            }
        }
        panic!("needle {needle:?} not on screen");
    }

    let set = detect_glyph_set();
    let on_marker = set.toggle_on();
    let off_marker = set.toggle_off();
    let _ = GlyphSet::Rich;
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    let buf = render_buffer(&app, 100, 28);
    // Glyph cell and a label cell of the same item share the on-style.
    for needle in [
        format!("{on_marker} auto-memory"),
        "auto-memory".to_string(),
    ] {
        let st = style_at(&buf, &needle);
        assert_eq!(st.fg, Some(Color::Cyan), "on item is Cyan: {needle}");
        assert!(
            st.add_modifier.contains(Modifier::BOLD),
            "on item is bold: {needle}"
        );
    }

    app.sessions
        .current
        .capabilities
        .memory
        .set_toggles(ToggleState {
            auto_memory: false,
            auto_dream: false,
            recap: false,
            recap_idle_secs: 300,
            auto_approve_delay_secs: 5,
        });
    let buf = render_buffer(&app, 100, 28);
    for needle in [
        format!("{off_marker} auto-memory"),
        "auto-memory".to_string(),
    ] {
        let st = style_at(&buf, &needle);
        assert_eq!(st.fg, Some(Color::DarkGray), "off item is dim: {needle}");
        assert!(
            !st.add_modifier.contains(Modifier::BOLD),
            "off item is not bold: {needle}"
        );
    }

    app.sessions
        .current
        .capabilities
        .memory
        .begin_toggle(RequestId(1), MemoryToggleWhich::Dream);
    let buf = render_buffer(&app, 100, 28);
    let pending = set.toggle_pending();
    let st = style_at(&buf, &format!("{pending} auto-dream"));
    assert_eq!(st.fg, Some(Color::Cyan), "pending item is Cyan");
    assert!(
        !st.add_modifier.contains(Modifier::BOLD),
        "pending is not bold — bold is reserved for confirmed on"
    );
}

#[test]
fn test_memory_toggle_no_carrier() {
    let mut app = working();
    let handled = app.run_tui_local_command("memory toggle auto");
    assert!(handled, "toggle subcommand handled");
    let out = render(&app);
    assert!(
        out.contains("not connected"),
        "disconnected app reports not connected:\n{out}"
    );
}

#[test]
fn test_memory_toggle_bad_arg() {
    let mut app = working();
    let handled = app.run_tui_local_command("memory toggle bogus");
    assert!(handled, "bad toggle still handled");
    let out = render(&app);
    assert!(
        out.contains("/memory toggle auto|dream"),
        "usage names both switches:\n{out}"
    );
}

#[test]
fn test_memory_pane_empty_state() {
    let mut app = working();
    app.sessions.current.capabilities.memory.entries.clear();
    app.ui.panes.memory.set_cursor(0);
    app.run_command(SlashCommand::Memory);
    let out = render(&app);
    assert!(out.contains("0 memories"), "zero count missing:\n{out}");
    assert!(
        out.contains("no memories yet"),
        "empty hint missing:\n{out}"
    );
}

#[test]
fn test_memory_pane_renders_tag() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    let out = render_text(&app, 100, 28);
    assert!(
        out.contains("scope: project"),
        "the physical scope carries its field name:\n{out}"
    );
    assert!(out.contains("build-gate"), "key missing:\n{out}");
    assert!(
        out.contains("source: project · age:"),
        "the semantic source and age carry their field names:\n{out}"
    );
}

#[test]
fn test_scope_tab_narrows_list() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    let all = render(&app);
    assert!(all.contains("3 memories"), "All shows all three:\n{all}");
    assert!(all.contains("[All]"), "All tab active");
    app.cycle_memory_scope();
    let user = render(&app);
    assert!(user.contains("1 memory"), "User narrows to one:\n{user}");
    assert!(user.contains("comment-style"), "user-scoped entry shows");
    assert!(
        !user.contains("build-gate"),
        "project-scoped hidden under User"
    );
    assert!(user.contains("[User]"), "User tab active");
    app.cycle_memory_scope();
    let project = render(&app);
    assert!(project.contains("build-gate"), "project-scoped shows");
    assert!(
        !project.contains("comment-style"),
        "user-scoped hidden under Project"
    );
    assert!(project.contains("[Project]"), "Project tab active");
    app.cycle_memory_scope();
    let auto = render(&app);
    assert!(auto.contains("spec-driven"), "auto-scoped shows");
    assert!(auto.contains("[Auto]"), "Auto tab active");
    app.cycle_memory_scope();
    let archived = render(&app);
    assert!(archived.contains("[Archived]"), "Archived tab active");
    app.cycle_memory_scope();
    let back = render(&app);
    assert!(back.contains("[All]"), "cycle wraps to All");
    assert!(back.contains("3 memories"), "All shows all three again");
}

/// A pending flip renders ◍ in the header, and the same switch cannot be
/// submitted twice while its flip is in flight; the other switch stays
/// operable.
#[test]
fn test_pending_blocks_repeat_toggle() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .begin_toggle(RequestId(1), MemoryToggleWhich::Auto)
    );
    assert!(
        !app.sessions
            .current
            .capabilities
            .memory
            .begin_toggle(RequestId(2), MemoryToggleWhich::Auto),
        "a repeat press on the flipping switch is dropped"
    );
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .begin_toggle(RequestId(3), MemoryToggleWhich::Dream),
        "the other switch stays operable"
    );
    let out = render(&app);
    let pending = detect_glyph_set().toggle_pending();
    assert!(
        out.contains(&format!("{pending} auto-memory")),
        "pending renders its own mark:\n{out}"
    );
    assert!(
        out.contains(&format!("{pending} auto-dream")),
        "pending renders its own mark:\n{out}"
    );
}

/// A repeat forget of a key already in flight is dropped; a different key
/// stays operable, mirroring the toggle guard.
#[test]
fn test_forget_pending_blocks_repeat() {
    let mut app = working();
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .begin_forget(RequestId(1), "gate".into())
    );
    assert!(
        !app.sessions
            .current
            .capabilities
            .memory
            .begin_forget(RequestId(2), "gate".into()),
        "a repeat forget of the same key is dropped"
    );
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .begin_forget(RequestId(3), "other".into()),
        "a different key stays operable"
    );
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_forget_keys(),
        vec!["gate".to_string(), "other".to_string()]
    );
}

/// A connection loss sweeps every in-flight pane mark: no reply can ever
/// land for them, so a sticky pending mark would refuse its switch forever.
/// A completed open detail is not pending and survives the sweep.
#[test]
fn test_connection_loss_clears_pending() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.sessions
        .current
        .capabilities
        .memory
        .begin_toggle(RequestId(1), MemoryToggleWhich::Auto);
    app.ui
        .panes
        .memory
        .request_detail(RequestId(2), "completed".into());
    app.ui.panes.memory.apply_detail(
        RequestId(2),
        Some(MemoryDetail {
            key: "completed".into(),
            content: "body".into(),
            source: "feedback".into(),
            description: "body".into(),
            mtime_secs: 1,
        }),
    );
    app.handle_agent_message(SessionMessage::Connection(ConnectionEvent::Lost {
        cause: "connection lost".into(),
        not_sent: Vec::new(),
    }));
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_toggle_count(),
        0,
        "toggle mark swept"
    );
    assert!(
        app.ui.panes.memory.detail().is_some(),
        "an open detail is completed state and survives"
    );
    assert!(
        !render(&app).contains('◍'),
        "no pending mark left on screen:\n{}",
        render(&app)
    );
}

/// A loading detail is pending too — a connection loss sweeps it, so no
/// detail view sticks on a fetch that can never land.
#[test]
fn test_connection_loss_sweeps_detail() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.ui
        .panes
        .memory
        .request_detail(RequestId(2), "loading".into());
    app.handle_agent_message(SessionMessage::Connection(ConnectionEvent::Lost {
        cause: "connection lost".into(),
        not_sent: Vec::new(),
    }));
    assert!(
        app.ui.panes.memory.detail().is_none(),
        "loading detail swept"
    );
}

/// An ordinary run failure keeps in-flight pane marks: the driver is still
/// alive, so their replies can still land.
#[test]
fn test_run_error_keeps_pending() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.sessions
        .current
        .capabilities
        .memory
        .begin_toggle(RequestId(1), MemoryToggleWhich::Auto);
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(3),
        response: ServerResponse::Done {
            result: Err(RunError {
                category: "provider_exhausted".into(),
                message: "provider exhausted: timeout".into(),
            }),
        },
    });
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .toggle_pending(MemoryToggleWhich::Auto),
        "the pending flip survives a run failure"
    );
}

/// A toggle pressed after the driver died must not register a pending flip:
/// the send fails synchronously, the registration rolls back, and the pane
/// writes a connection-lost failure line instead of waiting on a reply that
/// can never arrive.
#[test]
fn test_dead_driver_toggle_rollback() {
    /// A transport whose handshake fails immediately, so the driver exits
    /// (dropping the command receiver) before translating anything.
    struct FailOnConnect;
    impl Transport for FailOnConnect {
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

    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("runtime");
    let client = Client::new(Box::new(FailOnConnect));
    let (agent_tx, agent_rx) = channel::<SessionMessage>();
    let mut session = SessionConnection::spawn(client, agent_tx, agent_rx, &runtime);
    // Synchronization point: the driver drops the command receiver before
    // emitting ConnectionLost, so once the event is observed the enqueue
    // below fails deterministically — no sleep involved.
    let msg = session
        .poll_startup(Duration::from_secs(5))
        .expect("the dying driver emits ConnectionLost");
    assert!(
        matches!(
            msg,
            SessionMessage::Connection(ConnectionEvent::Lost { .. })
        ),
        "driver death is the typed event, got {msg:?}"
    );

    let mut app = working();
    app.sessions.current.connection = Some(session);
    app.run_command(SlashCommand::Memory);
    app.toggle_memory_setting(MemoryToggleWhich::Auto);
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_toggle_count(),
        0,
        "the refused flip left no pending mark"
    );
    assert!(
        app.sessions.current.transcript.iter().any(|l| matches!(
            l,
            TranscriptLine::System(s)
                if s.contains("couldn't toggle auto-memory — connection lost")
        )),
        "the failure line names the switch and the cause"
    );
    // The switch stays operable: a repeat press is refused the same way
    // instead of being swallowed by a stuck pending mark.
    app.toggle_memory_setting(MemoryToggleWhich::Auto);
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_toggle_count(),
        0
    );
    // Symmetry: the cursor actions roll back the same way.
    app.forget_memory_at_cursor();
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_forget_keys()
            .is_empty(),
        "the refused forget left no pending mark"
    );
    assert!(
        app.sessions.current.transcript.iter().any(|l| matches!(
            l,
            TranscriptLine::System(s) if s.contains("couldn't forget build-gate — connection lost")
        )),
        "the forget failure line names the key and the cause"
    );
    app.show_memory_at_cursor();
    assert!(
        app.ui.panes.memory.detail().is_none(),
        "the refused show left no loading detail"
    );
}

/// The matching toggle reply clears the pending mark, applies the new
/// state, and writes the confirmed outcome to the transcript.
#[test]
fn test_toggle_reply_writes_outcome() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.sessions
        .current
        .capabilities
        .memory
        .begin_toggle(RequestId(7), MemoryToggleWhich::Auto);
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(7),
        response: ServerResponse::MemoryToggleState {
            state: ToggleState {
                auto_memory: false,
                auto_dream: true,
                recap: false,
                recap_idle_secs: 300,
                auto_approve_delay_secs: 5,
            },
        },
    });
    assert!(
        app.sessions.current.transcript.iter().any(|l| matches!(
            l,
            TranscriptLine::System(s) if s.as_str() == "auto-memory off"
        )),
        "the outcome names the switch and its new state"
    );
    let out = render(&app);
    assert!(
        out.contains(if GlyphSet::Rich == detect_glyph_set() {
            "◌ auto-memory"
        } else {
            "[ ] auto-memory"
        }),
        "pending cleared, off renders the empty marker:\n{out}"
    );
}

/// A pane-open toggle-state read applies the snapshot but writes no
/// transcript — only a pending flip produces an outcome line.
#[test]
fn test_toggle_read_skips_transcript() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    let before = app.sessions.current.transcript.len();
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(99),
        response: ServerResponse::MemoryToggleState {
            state: ToggleState {
                auto_memory: false,
                auto_dream: true,
                recap: false,
                recap_idle_secs: 300,
                auto_approve_delay_secs: 5,
            },
        },
    });
    assert!(
        !app.sessions
            .current
            .capabilities
            .memory
            .toggles()
            .auto_memory,
        "the snapshot still applies"
    );
    assert_eq!(
        app.sessions.current.transcript.len(),
        before,
        "a plain state read writes no outcome"
    );
}

/// A forget's re-list writes the outcome only when the list reply matches
/// the registered pending action.
#[test]
fn test_forget_reply_writes_outcome() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.sessions
        .current
        .capabilities
        .memory
        .begin_forget(RequestId(8), "build-gate".to_string());
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(8),
        response: ServerResponse::MemoryList { entries: vec![] },
    });
    assert!(
        app.sessions.current.transcript.iter().any(|l| matches!(
            l,
            TranscriptLine::System(s) if s.as_str() == "forgot build-gate"
        )),
        "the confirmed forget writes one outcome"
    );
    assert!(
        app.sessions
            .current
            .capabilities
            .memory
            .pending_forget_keys()
            .is_empty(),
        "the pending action cleared"
    );
}

/// A failed toggle names the action and the switch, keeps the header on
/// the old value, and clears the pending mark.
#[test]
fn test_toggle_failure_names_action() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.sessions
        .current
        .capabilities
        .memory
        .begin_toggle(RequestId(9), MemoryToggleWhich::Auto);
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(9),
        response: ServerResponse::Error {
            message: "failed to save settings".to_string(),
        },
    });
    assert!(
        app.sessions.current.transcript.iter().any(|l| matches!(
            l,
            TranscriptLine::System(s) if s.contains("couldn't toggle auto-memory")
                && s.contains("failed to save settings")
        )),
        "the failure names the action and the cause"
    );
    let out = render(&app);
    let on_marker = if GlyphSet::Rich == detect_glyph_set() {
        "◉"
    } else {
        "[x]"
    };
    assert!(
        out.contains(&format!("{on_marker} auto-memory")),
        "the header keeps the unchanged value:\n{out}"
    );
    assert!(
        !out.contains(detect_glyph_set().toggle_pending()),
        "the pending mark cleared"
    );
}

/// A failed forget names the key that could not be deleted.
#[test]
fn test_forget_failure_names_action() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    app.sessions
        .current
        .capabilities
        .memory
        .begin_forget(RequestId(10), "build-gate".to_string());
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(10),
        response: ServerResponse::Error {
            message: "permission denied".to_string(),
        },
    });
    assert!(
        app.sessions.current.transcript.iter().any(|l| matches!(
            l,
            TranscriptLine::System(s) if s.contains("couldn't forget build-gate")
                && s.contains("permission denied")
        )),
        "the failure names the key and the cause"
    );
}

/// The footer is one logical action row at normal width and wraps as one
/// unit on narrow terminals without dropping any action.
#[test]
fn test_footer_wraps_when_narrow() {
    let mut app = working();
    app.run_command(SlashCommand::Memory);
    let wide = render_text(&app, 100, 28);
    let on_marker = if GlyphSet::Rich == detect_glyph_set() {
        "◉"
    } else {
        "[x]"
    };
    let select_hint = format!("{} select", key_text(KeyLabel::UpDown));
    assert!(
        wide.contains(&format!(
            "{select_hint} · Enter open · d remove · Esc close"
        )),
        "wide footer follows the sibling-pane grammar:\n{wide}"
    );
    assert!(
        wide.contains(&format!("a toggle {on_marker} auto-memory"))
            && wide.contains(&format!("c toggle {on_marker} auto-dream")),
        "toggle hints stay mapped to their status:\n{wide}"
    );
    assert!(
        wide.contains(&format!(
            "Tab/{} switch scope",
            key_text(KeyLabel::LeftRight)
        )),
        "scope hint stays by tabs:\n{wide}"
    );
    let narrow = render_text(&app, 54, 28);
    for hint in [
        select_hint.as_str(),
        "a toggle",
        "Tab/",
        "switch scope",
        "Esc close",
    ] {
        assert!(
            narrow.contains(hint),
            "narrow layout keeps {hint}:\n{narrow}"
        );
    }
    assert!(
        narrow.contains(&key_text(KeyLabel::LeftRight)),
        "narrow layout keeps the scope arrow key:\n{narrow}"
    );
}

/// The /memory <key> show path ships a MemoryShow request naming that key.
#[test]
fn test_memory_show_ships_query() {
    let (mut app, events) = live_session();
    app.run_tui_local_command("memory setup");
    let req = wait_for_request(&events, |p| matches!(p, FrontendRequest::MemoryShow { .. }));
    assert_eq!(req.req_id.0, 0, "first request on a fresh session");
    match req.payload {
        FrontendRequest::MemoryShow { key } => assert_eq!(key, "setup"),
        other => panic!("unexpected request: {other:?}"),
    }
}

/// Archived entries stay hidden from active tabs, render on the Archived tab
/// with a restore hint, ship MemoryRestore on r, and record a receipt once
/// confirmed.
#[test]
fn test_archived_tab_restores_entry() {
    let (mut app, events) = live_session();
    app.run_command(SlashCommand::Memory);
    let _initial = wait_for_request(&events, |p| matches!(p, FrontendRequest::MemoryList));
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(0),
        response: ServerResponse::MemoryList {
            entries: vec![
                MemorySummaryEntry {
                    key: "active-rule".into(),
                    description: "stays in active tabs".into(),
                    source: "feedback".into(),
                    scope: "project".into(),
                    mtime_secs: 10,
                    archived: false,
                },
                MemorySummaryEntry {
                    key: "archived-lesson".into(),
                    description: "restorable archived lesson".into(),
                    source: "feedback".into(),
                    scope: "auto".into(),
                    mtime_secs: 9,
                    archived: true,
                },
            ],
        },
    });
    let all_view = render(&app);
    assert!(all_view.contains("active-rule"));
    assert!(
        !all_view.contains("archived-lesson"),
        "archived entry excluded from All tab:\n{all_view}"
    );

    // Left from All wraps directly to Archived.
    handle_working(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.memory.scope(), MemoryScopeTab::Archived);
    let archived_view = render(&app);
    assert!(archived_view.contains("archived-lesson"));
    assert!(archived_view.contains("r restore"));

    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
    );
    let req = wait_for_request(&events, |p| {
        matches!(p, FrontendRequest::MemoryRestore { .. })
    });
    match &req.payload {
        FrontendRequest::MemoryRestore { key, scope } => {
            assert_eq!(key, "archived-lesson");
            assert_eq!(scope, "auto");
        }
        other => panic!("unexpected request: {other:?}"),
    }

    app.handle_agent_message(SessionMessage::Response {
        request: req.req_id,
        response: ServerResponse::MemoryList {
            entries: vec![MemorySummaryEntry {
                key: "archived-lesson".into(),
                description: "restorable archived lesson".into(),
                source: "feedback".into(),
                scope: "auto".into(),
                mtime_secs: 20,
                archived: false,
            }],
        },
    });
    let empty_archived = render(&app);
    assert!(empty_archived.contains("(no archived memories)"));
    let transcript = format!("{:?}", app.sessions.current.transcript);
    assert!(
        transcript.contains("restored archived-lesson"),
        "confirmed restore writes one transcript receipt: {transcript}"
    );

    app.run_tui_local_command("memory restore manual-key");
    let cmd_req = wait_for_request(&events, |p| {
        matches!(p, FrontendRequest::MemoryRestore { .. })
    });
    match cmd_req.payload {
        FrontendRequest::MemoryRestore { key, scope } => {
            assert_eq!(key, "manual-key");
            assert_eq!(scope, "auto");
        }
        other => panic!("unexpected request: {other:?}"),
    }
    let fail = App::memory_failure_line(
        MemoryAction::Restore {
            key: "manual-key".into(),
        },
        "io error",
    );
    assert_eq!(fail, "couldn't restore manual-key — io error");
}
