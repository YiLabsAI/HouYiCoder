//! Terminal lifecycle, event loop, and top-level input routing.
//! Screen-specific behavior remains in the view and key modules.

pub mod state;

mod event_loop;
pub(crate) mod frame_buffer;
pub(crate) mod frame_clock;
mod pointer;
pub(crate) mod wake;

pub use self::wake::notify_ui_wake;

pub(crate) use self::pointer::handle_mouse;
/// The synchronized-frame markers the frame writer brackets a draw with.
pub(crate) use houyicoder_platform::desktop::terminal::SYNC_BEGIN;
pub(crate) use houyicoder_platform::desktop::terminal::SYNC_END;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Frame, Terminal};
use ratatui_crossterm::CrosstermBackend;
use std::error::Error;
use std::io::{self, BufWriter, Write, stdout};
use std::time::{Duration, Instant};

use crate::agent_message::ClientCommand;
use crate::app::event_loop::{BracketedWriter, TerminalWriter};
use crate::app::frame_buffer::{FRAME_BUFFER_BYTES, FrameBuffer};
use crate::app::wake::ui_wake;
use crate::composition::{FrontendStartup, SessionHandoff, build_app};
use crate::input::terminal_events::EventReader;
use crate::keys;
use crate::keys::filter::KeyFilter;
use crate::keys::pane_predicates::child_action_pending;
use crate::notifications::{NotifKind, Notification};
use crate::selection::region::{Region, RegionIntent, RegionView, TranscriptRegion, paint_overlay};
use crate::state::{App, Screen};
use crate::terminal_guard::{CrosstermModes, TerminalGuard, terminal_modes_held};
use crate::termination::{TerminationWatch, watch_termination};
use crate::ui::TerminalState;
use crate::ui::selection::paint_regions;

/// Run the alternate-screen TUI and restore terminal state on exit.
/// Mouse input belongs to in-app scrolling and selection while active.
type ResumeBuilder = Box<dyn Fn(&str) -> Result<(SessionHandoff, FrontendStartup), Box<dyn Error>>>;

pub fn run_with_runner(
    bundle: SessionHandoff,
    startup: FrontendStartup,
    resume_builder: Option<ResumeBuilder>,
) -> io::Result<Option<String>> {
    // The guard owns every terminal mode change below, so an early return or
    // a panic unwinding past this loop restores the console. The watch is
    // installed before the guard so a termination signal between taking the
    // modes and hearing a signal still reaches the loop's teardown path.
    let termination = {
        let wake = ui_wake();
        watch_termination(move || wake.wake())?
    };
    let mut guard = TerminalGuard::acquire(CrosstermModes::default())?;
    // The frame buffer stages every byte a draw issues, including the screen
    // clear a shrink sends through an immediate flush, so one synchronized
    // frame reaches its inner writer as one write and one flush.
    let (backend, frame) = frame_backend(BufWriter::with_capacity(FRAME_BUFFER_BYTES, stdout()));
    let mut terminal = Terminal::new(backend)?;
    let mut app = build_app(bundle, startup);
    app.startup_handshake(Duration::from_secs(2));
    {
        let mut writer = TerminalWriter::with_completion(&mut terminal, frame);
        let mut bracketed = BracketedWriter::new(&mut writer);
        event_loop::run(
            &mut app,
            EventReader::shared(),
            ui_wake(),
            &termination,
            &mut bracketed,
            resume_builder.as_deref(),
        )?;
    }

    // Restore the terminal modes the guard owns. The tab title and the
    // progress indicator are restored inside the guard's teardown, so this is
    // the one teardown step the loop has to drive explicitly.
    tracing::info!(
        quit = app.ui.quit,
        signal = termination.requested(),
        "TUI run loop exiting"
    );
    guard.release();
    Ok(app.exit_target(&termination))
}

impl App {
    /// What the loop hands up when it ends. A signal ends the process, not
    /// the session: the run in flight is cancelled and a queued resume target
    /// is dropped. A normal quit hands up whatever the queue holds.
    fn exit_target(&mut self, termination: &TerminationWatch) -> Option<String> {
        if termination.requested() {
            self.stop_for_signal();
            return None;
        }
        self.ui.input.queue.drain_resume_target()
    }
}

/// Apply one terminal event and report whether the view changed.
pub(crate) fn handle_event(
    app: &mut App,
    event: Event,
    filter: &mut KeyFilter,
) -> io::Result<bool> {
    match event {
        Event::Key(k) => {
            // A release, a held action key, and the second press of one
            // non-BMP character change nothing and need no redraw.
            if !filter.admit(app, &k, Instant::now()) {
                return Ok(false);
            }
            // Text pasted just before this key belongs before it. The run loop
            // waits out the paste gap before routing, so a key pressed within
            // that gap must route the buffered text first or it would act on a
            // draft without it (an Enter would submit an empty box).
            app.flush_pending_paste_now();
            handle_key(app, k);
            Ok(true)
        }
        Event::Mouse(m) => Ok(handle_mouse(app, m)),
        Event::Paste(data) => {
            // A card that owns the keyboard owns the paste too: the composer
            // is not receiving keys while it is up, so text pasted into its
            // Other row would otherwise land in a draft nobody can see.
            if let Some(aq) = app.ask_question_mut()
                && aq.cursor_on_other()
            {
                aq.append_other(&data);
                return Ok(true);
            }
            // Accumulate chunks (large pastes arrive in multiple Paste
            // events). Flushed in the run loop when the gap exceeds 50ms.
            if let Some(buf) = app.ui.input.pending_paste.buffer.as_mut() {
                buf.push_str(&data);
            } else {
                app.ui.input.pending_paste.buffer = Some(data);
            }
            app.ui.input.pending_paste.last = Some(Instant::now());
            Ok(true)
        }
        Event::Resize(_, _) => {
            request_mouse_modes(&mut app.ui.terminal);
            Ok(true)
        }
        Event::FocusGained => {
            request_mouse_modes(&mut app.ui.terminal);
            app.ui.terminal.focused = true;
            app.report_focus(true);
            Ok(true)
        }
        Event::FocusLost => {
            // Keep the logical caret position while hiding it from an
            // unfocused terminal so input composition resumes correctly.
            app.ui.terminal.focused = false;
            app.report_focus(false);
            Ok(true)
        }
    }
}

/// Build the frame buffer and its crossterm backend from one writer, so the
/// backend and the writer completion handle share the same staged buffer.
pub(crate) fn frame_backend<W: Write>(
    writer: W,
) -> (CrosstermBackend<FrameBuffer<W>>, FrameBuffer<W>) {
    let frame = FrameBuffer::new(writer);
    let backend = CrosstermBackend::new(frame.clone());
    (backend, frame)
}

/// Record that the next frame must reassert the mouse report modes, gated on
/// the terminal guard holding them so a bare test app never asks for a write.
fn request_mouse_modes(terminal: &mut TerminalState) {
    request_mouse_modes_if_held(terminal, terminal_modes_held());
}

fn request_mouse_modes_if_held(terminal: &mut TerminalState, held: bool) {
    if held {
        terminal.reassert_mouse_modes = true;
    }
}

/// Paint each region's selection after layout and before the frame flush.
/// Transcript coordinates include scroll offset; pane coordinates are local.
pub(crate) fn apply_selection_overlay(f: &mut Frame, app: &App) {
    let buf = f.buffer_mut();
    let scroll_top = app.active_scroll().top_offset();
    {
        let rows = app.ui.frame.layout.last_transcript_rows.borrow();
        // The ends are named by the lines under them, so resolve them into
        // the rows this frame drew before the range is mapped to screen rows.
        let ids = app.ui.frame.layout.last_all_ids.borrow();
        let sel = app.ui.selection.transcript.resolved(&*ids);
        paint_overlay(
            buf,
            app.ui.frame.layout.transcript_rect.get(),
            &*rows,
            &sel,
            scroll_top,
        );
    }
    paint_regions(buf, app);
}

impl App {
    /// The pieces a selection leaf may read: the selections, the last frame,
    /// the transcript's top row, and the clipboard. Handing a leaf this
    /// instead of the App keeps a gesture off domain state; its effects come
    /// back as a RegionIntent.
    pub(crate) fn region_view(&mut self) -> RegionView<'_> {
        let scroll_top = self.active_scroll().top_offset();
        RegionView {
            selections: &mut self.ui.selection,
            frame: &self.ui.frame,
            scroll_top,
            clipboard: self.ui.clipboard.as_ref(),
            copy_results: &self.ui.notifications.copy_receipts,
            expanded: &self.ui.transcript_view.expanded,
        }
    }

    /// Drain the copy receipts a background write delivered, raising one
    /// toast per receipt. Answers whether anything was raised, so the loop
    /// can mark the frame dirty. The wake raised on send is what brings the
    /// loop back; a receipt that lands between passes waits in the queue.
    pub(crate) fn poll_copy_results(&mut self) -> bool {
        self.ui.notifications.drain_copy_receipts()
    }

    /// Perform what a gesture asked for. The leaf decided which row it acted
    /// on from the published frame; this is where the domain state changes
    /// and where a copy raises its notice.
    pub(crate) fn apply_region_intent(&mut self, intent: RegionIntent) {
        match intent {
            RegionIntent::None => {}
            RegionIntent::ToggleFold(ri) => {
                self.toggle_fold_at_row(ri);
                self.clear_transcript_click();
            }
            RegionIntent::ToggleSubagent(ri) => {
                self.toggle_subagent_expand_at_row(ri);
                self.clear_transcript_click();
            }
            // A row publishes a turn handle exactly when it offers a toggle,
            // but the toggle can decline. It then falls through to collapse
            // and release, the way one click always did.
            RegionIntent::ToggleThinking(ri) => {
                if self.toggle_thinking_expand_at_row(ri) {
                    self.clear_transcript_click();
                } else {
                    self.apply_region_intent(RegionIntent::CollapseUnderAnchor);
                }
            }
            RegionIntent::CollapseUnderAnchor => {
                if self.collapse_expanded_under_anchor() {
                    self.ui.selection.transcript.last_click = None;
                } else {
                    let intent = TranscriptRegion {
                        view: self.region_view(),
                    }
                    .release();
                    self.apply_region_intent(intent);
                }
            }
            RegionIntent::DrillChild(child_sid) => {
                self.enter_teammate_view_for_sid(&child_sid, true);
                self.clear_transcript_click();
            }
            RegionIntent::ToggleResult(ri) => {
                let id = self.ui.frame.keys.borrow().callid_at(ri);
                if let Some(id) = id {
                    self.ui.transcript_view.toggle_result(id);
                    self.clear_transcript_click();
                }
            }
            RegionIntent::ToggleApprovalExpand => {
                if let Some(card) = self.approval_mut() {
                    card.expanded = !card.expanded;
                    card.scroll_offset = 0;
                }
                self.ui.selection.approval.last_click = None;
                self.ui.selection.approval.clear();
            }
            RegionIntent::ScrollUp => self.scroll_transcript_line_up(1),
            RegionIntent::ScrollDown => self.scroll_transcript_line_down(1),
            RegionIntent::Copied => {
                // The write already started on a background thread; the
                // toast arrives when poll_copy_results drains the receipt,
                // so nothing is claimed before the result is known.
            }
        }
    }

    /// A toggle consumed the click: it must not also read as a fresh click on
    /// the next press.
    fn clear_transcript_click(&mut self) {
        self.ui.selection.transcript.last_click = None;
        self.ui.selection.transcript.clear();
    }
}

/// Dispatch a key to the right handler based on screen and overlays.
impl App {
    /// Stop every running child, behind a two-press confirmation: the first
    /// press raises the notice, the second within its window sends the stop.
    /// Stopping a whole fan-out is not undoable, so the chord is never a
    /// single keystroke.
    fn confirm_kill_all_children(&mut self, running: usize) {
        let pending = self
            .ui
            .notifications
            .current()
            .is_some_and(|n| n.key == "kill-agents-confirm");
        if pending {
            self.ui.notifications.remove("kill-agents-confirm");
            if let Err(e) = self.enqueue(ClientCommand::KillAllChildren) {
                self.system_line(App::enqueue_failure_line("stop", e));
            }
            return;
        }
        self.ui.notifications.add(Notification::immediate(
            "kill-agents-confirm",
            NotifKind::Text {
                text: format!(
                    "Press S again to stop {running} background agent{}",
                    if running == 1 { "" } else { "s" }
                ),
                color: None,
            },
            Duration::from_millis(2000),
        ));
    }
}

pub(crate) fn handle_key(app: &mut App, k: KeyEvent) {
    if app.pending_trust().is_some() {
        keys::handle_trust(app, k);
        return;
    }
    // ctrl+C copies a selection (with a toast); interrupts a running turn or
    // a running direct shell command; otherwise no-op. It never quits -- the
    // panic key is not an exit. Either case of the letter matches: a layout
    // can deliver the capitalized form with control held.
    if k.modifiers.contains(KeyModifiers::CONTROL) && matches!(k.code, KeyCode::Char('c' | 'C')) {
        if !app.copy_active_selection() && (app.agent_busy() || app.shell_run_active()) {
            app.abort_run();
        }
        return;
    }
    // A second ctrl+D while its short confirmation is visible exits. The
    // gesture works from any pane when the input box is empty and no text
    // submode is capturing keys; otherwise ctrl+D falls through to that
    // handler instead of quitting.
    if k.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(k.code, KeyCode::Char('d' | 'D'))
        && app.ui.input.editor.is_empty()
        && !app.captures_text_input()
    {
        let pending = app
            .ui
            .notifications
            .current()
            .is_some_and(|n| n.key == "exit-confirm");
        if pending {
            app.request_quit();
        } else {
            app.ui.notifications.add(Notification::immediate(
                "exit-confirm",
                NotifKind::Text {
                    text: "Press Ctrl+D again to exit".to_string(),
                    color: None,
                },
                Duration::from_millis(800),
            ));
        }
        return;
    }
    // s stops the selected child; a confirmed S stops all children. Esc keeps
    // its non-terminal interrupt role. Both are plain-key gestures: Ctrl+K is
    // the draft's kill-to-line-end, so it must not be read as a child stop
    // just because the draft happens to be empty.
    let plain_key = !k
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    if plain_key && child_action_pending(app) {
        let entries = &app.sessions.current.capabilities.fleet.entries;
        let running = entries.iter().filter(|e| e.outcome.is_none()).count();
        if k.code == KeyCode::Char('S') && running > 0 {
            app.confirm_kill_all_children(running);
            return;
        }
        if k.code == KeyCode::Char('s')
            && running > 0
            && let Some(i) = app.ui.panes.fleet.selected()
            && let Some(e) = entries.get(i).filter(|e| e.outcome.is_none())
        {
            if let Err(e) = app.enqueue(ClientCommand::KillChild {
                child_sid: e.agent_id.clone(),
            }) {
                app.system_line(App::enqueue_failure_line("stop", e));
            }
            return;
        }
        // No valid running selection: fall through so 's' types. A child
        // already detached takes no hand-over, so 'b' types there too rather
        // than sending a command the host discards.
        if k.code == KeyCode::Char('b')
            && running > 0
            && let Some(i) = app.ui.panes.fleet.selected()
            && let Some(e) = entries
                .get(i)
                .filter(|e| e.outcome.is_none() && e.foreground)
        {
            if let Err(e) = app.enqueue(ClientCommand::BackgroundChild {
                child_sid: e.agent_id.clone(),
            }) {
                app.system_line(App::enqueue_failure_line("background", e));
            }
            return;
        }
    }
    match app.ui.navigation.screen {
        Screen::Login => keys::handle_login(app, k),
        Screen::Working => keys::handle_working(app, k),
    }
}

#[cfg(test)]
mod tests;
