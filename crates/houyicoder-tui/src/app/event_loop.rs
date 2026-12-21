//! The event-driven run loop.
//!
//! One wake from any producer drains every source and draws at most one frame.
//! Frame spacing is held to the rate a terminal can usefully repaint, so a
//! paste or a token burst becomes one frame rather than hundreds.
//!
//! A quiet session still schedules a wake for each timer it owns, such as the
//! status poll or the child-completion debounce. Only a session with no live
//! timer blocks without one, and any producer ends that block.

use std::error::Error as StdError;
use std::io::{self, Error, Write};
use std::time::{Duration, Instant};

use crossterm::event::Event;
use houyicoder_platform::desktop::terminal::TerminalCaps;
use ratatui::Terminal;
use ratatui::backend::Backend;
use ratatui_crossterm::CrosstermBackend;

use super::frame_buffer::{FrameCompletion, NoFrameCompletion};
use super::{apply_selection_overlay, handle_event};
use crate::app::frame_clock::FrameClock;
use crate::app::wake::UiWake;
use crate::composition::ResumeBuilderRef;
use crate::input::terminal_events::EventReader;
use crate::keys::filter::KeyFilter;
use crate::selection::region::edge_scroll_if_at_edge;
use crate::session::ConnectionStatus;
use crate::state::{App, Pane};
use crate::terminal_guard::MOUSE_MODES;
use crate::terminal_guard::set_terminal_progress;
use crate::termination::TerminationWatch;
use crate::ui::switch_state::WAKE_DEBOUNCE;
use crate::view;

/// How long a resize burst waits for its trailing edge before drawing.
const RESIZE_COALESCE_INTERVAL: Duration = Duration::from_millis(16);

/// How often a live animation advances while nothing else happens.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(100);
/// How often the fleet strip's elapsed clocks advance.
const FLEET_CLOCK_INTERVAL: Duration = Duration::from_secs(1);
/// The gap that ends a paste, matching the paste accumulator's flush window.
const PASTE_FLUSH_GAP: Duration = Duration::from_millis(50);
/// How often a pointer held at the transcript edge scrolls one line.
///
/// The edge check runs on every wake, and a streaming reply or a fast mouse
/// wakes the loop hundreds of times a second; without its own cadence the
/// transcript would race away far faster than the user can read it.
const EDGE_SCROLL_INTERVAL: Duration = Duration::from_millis(100);

/// One frame of output.
pub(crate) trait FrameWriter {
    /// Draw the current state of the app.
    fn write_frame(&mut self, app: &mut App) -> io::Result<()>;

    /// Write bytes ahead of the frame they belong to, on the frame stream.
    /// The default is a no-op: a writer whose backend is not a writer cannot
    /// place the bytes, and its frames draw unbracketed.
    fn write_ahead(&mut self, _bytes: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// Write bytes behind a frame and flush them with it. Same default
    /// reasoning as write_ahead.
    fn write_behind(&mut self, _bytes: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// End the frame and release any buffer it staged, whether or not the
    /// terminal accepted synchronized markers. The default is a no-op for
    /// writers whose backend flushes each call.
    fn finish_frame(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A frame writer that draws to the terminal through a frame-sized buffer.
pub(crate) struct TerminalWriter<'a, B: Backend, C = NoFrameCompletion> {
    terminal: &'a mut Terminal<B>,
    completion: C,
}

impl<'a, B: Backend> TerminalWriter<'a, B> {
    /// A writer over the session's terminal.
    #[cfg(test)]
    pub(crate) fn new(terminal: &'a mut Terminal<B>) -> Self {
        Self {
            terminal,
            completion: NoFrameCompletion,
        }
    }
}

impl<'a, B: Backend, C: FrameCompletion> TerminalWriter<'a, B, C> {
    /// A writer whose completion handle stages and commits frame bytes.
    pub(crate) fn with_completion(terminal: &'a mut Terminal<B>, completion: C) -> Self {
        Self {
            terminal,
            completion,
        }
    }
}

/// Every backend error is reported as an io error, so the writer accepts any
/// ratatui backend instead of only those whose error already converts.
impl<'a, B: Backend, C: FrameCompletion> FrameWriter for TerminalWriter<'a, B, C>
where
    B::Error: StdError + Send + Sync + 'static,
{
    fn write_frame(&mut self, app: &mut App) -> io::Result<()> {
        app.load_older_frames();
        // Stage the frame: the draw writes into a fresh value, held aside
        // until the draw reports success.
        let published = app.ui.stage_frame();
        let drawn = self
            .terminal
            .draw(|f| {
                view::draw(f, app);
                apply_selection_overlay(f, app);
            })
            .map_err(Error::other);
        // A failed draw puts the last published frame back before the error
        // unwinds to the terminal guard, so nothing reads a half-written one.
        // The staged bytes stay uncommitted because the loop exits on the
        // error before finish_frame, so no partial frame reaches the stream.
        app.ui.complete_frame(published, drawn)?;
        // A canvas that reported no cells published no frame and has no
        // cursor to move; the draw call is the single size read, so a probe
        // the terminal cannot answer fails the frame there rather than here.
        if let Some((x, y)) = app.ui.frame.feedback.native_cursor_position.get()
            && let Err(e) = self.terminal.set_cursor_position((x, y))
        {
            tracing::warn!(error = %e, "cursor positioning failed");
        }
        if app.ui.terminal.take_reassert_mouse_modes() {
            self.completion.stage_bytes(MOUSE_MODES);
        }
        Ok(())
    }

    fn finish_frame(&mut self) -> io::Result<()> {
        self.completion.commit_frame()
    }
}

/// The frame writer with the synchronized-output bracket applied. The
/// backend the session drives is a crossterm backend over a writer, so the
/// marker bytes are written to the same stream as the frame instead of
/// racing a second one. A test double keeps the plain frame writer.
pub(crate) struct BracketedWriter<'a, 'b, W: Write, C: FrameCompletion = NoFrameCompletion> {
    writer: &'b mut TerminalWriter<'a, CrosstermBackend<W>, C>,
}

impl<'a, 'b, W, C> BracketedWriter<'a, 'b, W, C>
where
    W: Write,
    C: FrameCompletion,
{
    /// Wrap the session's writer so the frames it draws are bracketed.
    pub(crate) fn new(writer: &'b mut TerminalWriter<'a, CrosstermBackend<W>, C>) -> Self {
        BracketedWriter { writer }
    }
}

impl<W, C> FrameWriter for BracketedWriter<'_, '_, W, C>
where
    W: Write,
    C: FrameCompletion,
{
    fn write_frame(&mut self, app: &mut App) -> io::Result<()> {
        // The frame itself is the wrapped writer's; this writer adds only
        // the bracket when the terminal accepts one.
        self.writer.write_frame(app)
    }

    fn write_ahead(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.place_ahead(bytes)
    }

    fn write_behind(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.writer.place_behind(bytes)
    }

    fn finish_frame(&mut self) -> io::Result<()> {
        self.writer.finish_frame()
    }
}

/// The marker placement for the backend the session actually drives, which
/// is a crossterm backend over a writer: the marker bytes are written to the
/// frame stream through the backend's own writer. A generic backend keeps the
/// trait defaults, which place nothing.
impl<'a, W, C> TerminalWriter<'a, CrosstermBackend<W>, C>
where
    W: Write,
    C: FrameCompletion,
{
    /// Write bytes ahead of the frame they bracket, on the frame stream.
    pub(crate) fn place_ahead(&mut self, bytes: &[u8]) -> io::Result<()> {
        let backend = self.terminal.backend_mut();
        backend.write_all(bytes)
    }

    /// Write bytes behind the frame they bracket and flush the backend stream.
    /// The frame commits separately through the writer's finish_frame call.
    pub(crate) fn place_behind(&mut self, bytes: &[u8]) -> io::Result<()> {
        let backend = self.terminal.backend_mut();
        backend.write_all(bytes)?;
        Write::flush(backend)
    }
}

/// Run until the user quits or a termination signal arrives.
pub(crate) fn run(
    app: &mut App,
    reader: &EventReader,
    wake: &UiWake,
    termination: &TerminationWatch,
    writer: &mut impl FrameWriter,
    resume_builder: Option<&ResumeBuilderRef>,
) -> io::Result<()> {
    let mut dirty = true;
    // Tracks the last busy state reported to the terminal emulator through the
    // progress sequence, so the escape is written only on transitions.
    let mut reported_busy = false;
    let mut filter = KeyFilter::default();
    let mut clock = FrameClock::default();
    // The instant the last frame was painted. A busy session wakes for many
    // reasons that change nothing on the screen, and only the animation
    // cadence, not the wake rate, says when the spinner advances.
    let mut last_animation: Option<Instant> = None;
    let mut last_edge_scroll: Option<Instant> = None;
    let mut resize_deadline: Option<Instant> = None;
    while !termination.should_exit(app.ui.quit) {
        // One wake serves every producer: drain the whole terminal burst and
        // every protocol message before deciding what to draw.
        let drained = reader.drain();
        if drained.gone {
            // Nothing left to type into and no event left to draw: leaving
            // through the teardown restores what the guard took.
            tracing::warn!("terminal input channel closed, quitting");
            app.ui.quit = true;
        }
        let mut saw_resize = false;
        for event in drained.events {
            saw_resize |= matches!(event, Event::Resize(..));
            dirty |= handle_event(app, event, &mut filter)?;
        }
        if saw_resize {
            resize_deadline = Some(Instant::now() + RESIZE_COALESCE_INTERVAL);
        }
        dirty |= app.poll_agent();
        dirty |= app.poll_copy_results();
        if app.agent_busy() != reported_busy {
            if let Err(e) = set_terminal_progress(app.agent_busy()) {
                tracing::warn!(error = %e, "terminal progress update failed");
            }
            reported_busy = app.agent_busy();
        }
        // Idle drain consumes queued work only after a clean run; interrupted
        // work stays available for editing.
        app.idle_drain(resume_builder, &mut dirty);
        dirty |= app.drop_completed_fleet();
        let now = Instant::now();
        dirty |= app.tick_fleet_elapsed(now);
        dirty |= app.ui.notifications.tick(now);
        dirty |= app.tick_auto_approve(now);
        dirty |= app.tick_mcp_refresh(now);
        dirty |= app.tick_lsp_refresh(now);
        app.tick_tasks(now);
        dirty |= app.sessions.current.todos.prune(now);
        dirty |= app.pump_background_reads();
        if last_edge_scroll
            .is_none_or(|at| now.saturating_duration_since(at) >= EDGE_SCROLL_INTERVAL)
            && edge_scroll_if_at_edge(app)
        {
            dirty = true;
            last_edge_scroll = Some(now);
        }
        dirty |= app.flush_pending_paste();
        // A key, a card answer, or a signal handled above may have ended the
        // session. Leave before the frame window: a quitting loop must not
        // sleep out the cooldown or paint a frame nobody asked for.
        if termination.should_exit(app.ui.quit) {
            break;
        }
        // A live indicator redraws on its own cadence. Marking the frame here,
        // rather than drawing on every wake, keeps a session that is only
        // waiting for the model from repainting at the wake rate.
        let frame_now = Instant::now();
        dirty |= animation_due(app, last_animation, frame_now);
        resize_deadline = resize_deadline.filter(|deadline| frame_now < *deadline);
        if dirty && resize_deadline.is_none() {
            let now = Instant::now();
            if let Some(left) = clock.cooldown(now) {
                wait_out_frame(wake, app, termination, left);
                continue;
            }
            let bracket = TerminalCaps::detect().sync_output;
            if bracket {
                writer.write_ahead(super::SYNC_BEGIN)?;
            }
            writer.write_frame(app)?;
            if bracket {
                writer.write_behind(super::SYNC_END)?;
            }
            writer.finish_frame()?;
            let painted = Instant::now();
            clock.note_frame(painted);
            last_animation = Some(painted);
            dirty = false;
        }
        let timeout = wait_timeout(
            app,
            &clock,
            dirty,
            last_animation,
            resize_deadline,
            Instant::now(),
        );
        wake.wait(timeout);
    }
    Ok(())
}

/// Wait out the rest of a frame window, merging everything that arrives inside
/// it into the next frame.
///
/// A producer that keeps waking the loop (a token stream, a fast mouse) must
/// not turn the window into a spin: the wait repeats until the window closes,
/// and only a termination request leaves early.
fn wait_out_frame(wake: &UiWake, app: &App, termination: &TerminationWatch, left: Duration) {
    let deadline = Instant::now() + left;
    loop {
        if termination.should_exit(app.ui.quit) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        wake.wait(Some(remaining));
    }
}

/// How long the loop may block before a live timer needs the screen again.
/// None means nothing is live, so a quiet session sleeps until a producer
/// wakes it.
fn wait_timeout(
    app: &App,
    clock: &FrameClock,
    dirty: bool,
    last_animation: Option<Instant>,
    resize_deadline: Option<Instant>,
    now: Instant,
) -> Option<Duration> {
    if let Some(deadline) = resize_deadline {
        let remaining = deadline.saturating_duration_since(now);
        if !remaining.is_zero() && dirty {
            return Some(remaining);
        }
    }
    if dirty {
        return Some(clock.cooldown(now).unwrap_or_default());
    }
    let mut timeout: Option<Duration> = None;
    let mut within = |wait: Duration| {
        timeout = Some(timeout.map_or(wait, |current| current.min(wait)));
    };
    if let Some(deadline) = resize_deadline {
        within(deadline.saturating_duration_since(now));
    }
    // A live state changes without an event, so the loop has to come back on
    // a cadence even when nothing wakes it. Only a spinner repaints on that
    // cadence and so moves the last paint forward; every other live state
    // marks the frame when its own value moves, and subtracting an elapsed
    // paints it never caused would leave a zero wait that spins the loop.
    if animated(app) {
        let elapsed = last_animation.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        within(ANIMATION_INTERVAL.saturating_sub(elapsed));
    } else if wake_needed(app) {
        within(ANIMATION_INTERVAL);
    }
    // The idle wake batches near-simultaneous child completions. Nothing else
    // is scheduled while a session sits idle, so the debounce window itself
    // has to bring the loop back.
    if let Some(started) = app.ui.notification_wake.window_started {
        within(WAKE_DEBOUNCE.saturating_sub(now.saturating_duration_since(started)));
    }
    // A finished checklist clears itself once every row has been completed
    // for the visibility window.
    if let Some(left) = app.sessions.current.todos.clear_delay(now) {
        within(left);
    }
    if app
        .sessions
        .current
        .capabilities
        .fleet
        .entries
        .iter()
        .any(|entry| entry.outcome.is_none())
    {
        within(FLEET_CLOCK_INTERVAL);
    }
    if matches!(app.connection_status(), ConnectionStatus::Ready)
        && !app.reverse_request_in_flight()
    {
        // The status bar refreshes from a periodic query, so a live session
        // still wakes once per poll interval while a turn runs.
        within(app.sessions.current.capabilities.status.poll_remaining());
    }
    if dragging(app) {
        within(ANIMATION_INTERVAL);
    }
    if let Some(last) = app.ui.input.pending_paste.last {
        within(PASTE_FLUSH_GAP.saturating_sub(now.saturating_duration_since(last)));
    }
    timeout
}

/// Whether the loop must come back on a cadence at all: a spinner advances, a
/// notice clears itself, a card waits on a countdown, or the tasks pane polls
/// the server. None of these needs an event to change, so the loop schedules
/// a wake instead of sleeping until a producer arrives.
fn wake_needed(app: &App) -> bool {
    animated(app)
        || app.ui.notifications.current().is_some()
        || app.approval().is_some()
        || app.ask_question().is_some()
        || app.pending_trust().is_some()
        || app.ui.navigation.pane == Pane::Tasks
        // The /mcp pane asks again while a row is still settling, so an
        // idle pane has its own clock until the rows come to rest.
        || (app.ui.navigation.pane == Pane::Mcp && app.ui.panes.mcp_pane.refresh_scheduled())
        || (app.ui.navigation.pane == Pane::Lsp && app.ui.panes.lsp_pane.refresh_scheduled())
}

/// Whether something on screen advances on a clock of its own, so a frame has
/// to be drawn at the animation cadence rather than only when an event
/// changes state. The other live states above need a wake as well, but each
/// marks the frame dirty when its own visible value moves: a countdown steps
/// a second at a time, a notice clears at its deadline, and the tasks pane
/// draws when the server's answer arrives.
fn animated(app: &App) -> bool {
    app.agent_busy() || app.compacting() || app.shell_run_active()
}

/// Whether the next animation frame is due. A spinner advances at the
/// animation cadence, not on every wake: a token stream and a busy model wake
/// the loop far more often than the screen needs to change, and a frame drawn
/// on each of those wakes rebuilds a layout nothing on it moved.
fn animation_due(app: &App, last: Option<Instant>, now: Instant) -> bool {
    animated(app) && last.is_none_or(|at| now.saturating_duration_since(at) >= ANIMATION_INTERVAL)
}

/// Whether a pointer drag is in progress in any region. A drag scrolls at
/// the transcript edge without further events, so it needs a timer.
fn dragging(app: &App) -> bool {
    let selection = &app.ui.selection;
    selection.transcript.is_dragging
        || selection.pane.is_dragging
        || selection.status.is_dragging
        || selection.approval.is_dragging
        || selection.input.is_dragging
}

#[cfg(test)]
mod tests;
