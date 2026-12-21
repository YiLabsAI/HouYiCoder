//! The run loop's wake behavior: one message produces a frame promptly, a
//! burst of input produces one frame, a burst that changes nothing produces
//! none, and an empty canvas draws nothing.

use std::io::Write;
use std::mem::take;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, TestBackend};
use ratatui::layout::Rect;
use ratatui::{TerminalOptions, Viewport};
use ratatui_crossterm::CrosstermBackend;

use super::{
    ANIMATION_INTERVAL, BracketedWriter, FrameWriter, RESIZE_COALESCE_INTERVAL, TerminalWriter,
    animation_due, run, wait_timeout, wake_needed,
};
use crate::agent_message::{ServerEvent, SessionMessage};
use crate::app::frame_backend;
use crate::app::frame_clock::FrameClock;
use crate::app::wake::UiWake;
use crate::app::{SYNC_BEGIN, SYNC_END};
use crate::input::terminal_events::EventReader;
use crate::session::{AgentSender, SessionConnection};
use crate::state::{App, Pane};
use crate::terminal_guard::MOUSE_MODES;
use crate::termination::TerminationWatch;
use crate::test_harness::{RecordingSink, working_app};
use crate::ui::notifications::{NotifKind, Notification};

/// A writer that records when each frame was drawn and how many background
/// tasks the app held at the moment, then tells the test a frame landed.
struct RecordingWriter {
    frames: Vec<(Instant, u64)>,
    drawn: Sender<Instant>,
}

impl RecordingWriter {
    fn new(drawn: Sender<Instant>) -> Self {
        Self {
            frames: Vec::new(),
            drawn,
        }
    }
}

impl FrameWriter for RecordingWriter {
    fn write_frame(&mut self, app: &mut App) -> std::io::Result<()> {
        let now = Instant::now();
        self.frames
            .push((now, app.sessions.current.capabilities.tasks.revision()));
        self.drawn.send(now).ok();
        Ok(())
    }
}

/// A background-task change, the smallest message whose arrival changes app
/// state a frame can show.
fn task_changed() -> SessionMessage {
    SessionMessage::Event(ServerEvent::BackgroundTaskChanged {
        task: BackgroundTaskSnapshot {
            id: BackgroundTaskId(1),
            status: BackgroundTaskStatus::Running,
            command: "cargo test".to_string(),
            elapsed_ms: 0,
            exit_code: None,
        },
    })
}

/// An app whose connection is fed only by the sender the test holds, so a
/// push lands exactly like a driver message would.
fn app_reading(agent_rx: Receiver<SessionMessage>) -> App {
    let mut app = working_app();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(agent_rx));
    app
}

/// Wait for the first frame, then run the test's own action. The frame
/// receiver goes to the action so it can wait for the effect it caused
/// instead of sleeping until the effect is assumed to have landed.
fn after_first_frame<R: Send + 'static>(
    drawn: Receiver<Instant>,
    action: impl FnOnce(Receiver<Instant>) -> R + Send + 'static,
) -> thread::JoinHandle<R> {
    thread::spawn(move || {
        drawn
            .recv_timeout(Duration::from_secs(5))
            .expect("the first frame is drawn");
        action(drawn)
    })
}

/// A message pushed by the agent side with no keyboard input must reach a
/// frame. The loop is wake-driven, so a pushed message draws a frame without
/// waiting on a poll tick; the latch proves that happened, and a wall-clock
/// bound is not asserted because a shared CI runner varies too much for any
/// fixed budget to be stable.
#[test]
fn test_agent_message_reaches_frame() {
    let signal = UiWake::new();
    let (agent_tx, agent_rx) = channel();
    let sender = AgentSender::with_wake(agent_tx, Arc::clone(&signal));
    let (reader_tx, reader_rx) = channel();
    let reader = EventReader::over(reader_rx);
    let termination = TerminationWatch::for_test(false);
    let (drawn_tx, drawn_rx) = channel();
    let mut writer = RecordingWriter::new(drawn_tx);
    let mut app = app_reading(agent_rx);
    let wake = Arc::clone(&signal);
    let pusher = after_first_frame(drawn_rx, move |drawn| {
        let pushed = Instant::now();
        sender
            .send(task_changed())
            .expect("the loop holds the channel");
        // Latch on the frame the message caused, then end the session the way
        // a closed terminal does: the reader reports itself gone.
        drawn
            .recv_timeout(Duration::from_secs(5))
            .expect("the pushed message reaches a frame");
        drop(reader_tx);
        wake.wake();
        pushed
    });
    run(&mut app, &reader, &signal, &termination, &mut writer, None)
        .expect("the loop ends cleanly");
    let _pushed = pusher.join().expect("the pushing thread ends");
    assert!(
        writer.frames.iter().any(|(_, tasks)| *tasks > 0),
        "the pushed message reached a frame without keyboard input"
    );
}

/// Fifty pointer reports the reader delivers together change nothing on
/// screen, so they draw no frame. The message that follows proves the loop
/// is still drawing when the state does change.
#[test]
fn test_motion_draws_none() {
    let signal = UiWake::new();
    let (agent_tx, agent_rx) = channel();
    let sender = AgentSender::with_wake(agent_tx, Arc::clone(&signal));
    let (reader_tx, reader_rx) = channel();
    let reader = EventReader::over(reader_rx);
    let termination = TerminationWatch::for_test(false);
    let (drawn_tx, drawn_rx) = channel();
    let mut writer = RecordingWriter::new(drawn_tx);
    let mut app = app_reading(agent_rx);
    let wake = Arc::clone(&signal);
    let pusher = after_first_frame(drawn_rx, move |drawn| {
        for column in 0..50 {
            reader_tx
                .send(Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Moved,
                    column,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                }))
                .expect("the loop holds the reader");
        }
        wake.wake();
        sender
            .send(task_changed())
            .expect("the loop holds the channel");
        wake.wake();
        // Latch on the frame the message drew, then end the session.
        drawn
            .recv_timeout(Duration::from_secs(5))
            .expect("the pushed message reaches a frame");
        drop(reader_tx);
        wake.wake();
        Instant::now()
    });
    run(&mut app, &reader, &signal, &termination, &mut writer, None)
        .expect("the loop ends cleanly");
    pusher.join().expect("the pushing thread ends");
    // The first frame settles the loop and the second is the message's; a
    // frame for the burst would make this three.
    assert_eq!(
        writer.frames.len(),
        2,
        "the settling frame and the message frame, with no frame for the burst"
    );
}

/// A quit that lands while the loop handles a drain still ends it before the
/// frame window: a quitting loop must not wait out the cooldown or paint a
/// frame nobody asked for.
#[test]
fn test_quit_skips_draw() {
    let signal = UiWake::new();
    let (reader_tx, reader_rx) = channel();
    let reader = EventReader::over(reader_rx);
    let termination = TerminationWatch::for_test(false);
    let (drawn_tx, drawn_rx) = channel();
    let mut writer = RecordingWriter::new(drawn_tx);
    let mut app = working_app();
    let wake = Arc::clone(&signal);
    let pusher = after_first_frame(drawn_rx, move |_drawn| {
        // Two exit presses in one drain: the first raises the confirmation,
        // the second sets the quit flag, so the same turn is both dirty and
        // finished.
        for _ in 0..2 {
            reader_tx
                .send(Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char('d'),
                    KeyModifiers::CONTROL,
                    KeyEventKind::Press,
                )))
                .expect("the loop holds the reader");
        }
        wake.wake();
        drop(reader_tx);
        wake.wake();
        Instant::now()
    });
    run(&mut app, &reader, &signal, &termination, &mut writer, None)
        .expect("the loop ends cleanly");
    pusher.join().expect("the pushing thread ends");
    assert!(app.ui.quit, "the exit gesture reached the quit flag");
    assert_eq!(
        writer.frames.len(),
        1,
        "the quit left the loop before drawing a frame for the exit press"
    );
}

/// Typed text, Enter, and Esc arrive as one batch. The submit must start the
/// run before the Esc is handled, so the Esc cancels that run instead of
/// finding an idle session and doing nothing.
#[test]
fn test_submit_then_esc_aborts() {
    let signal = UiWake::new();
    let (agent_tx, agent_rx) = channel();
    let sender = AgentSender::with_wake(agent_tx, Arc::clone(&signal));
    let (reader_tx, reader_rx) = channel();
    let reader = EventReader::over(reader_rx);
    let termination = TerminationWatch::for_test(false);
    let (drawn_tx, _drawn_rx) = channel();
    let mut writer = RecordingWriter::new(drawn_tx);
    let mut app = app_reading(agent_rx);
    for code in [
        KeyCode::Char('h'),
        KeyCode::Char('i'),
        KeyCode::Enter,
        KeyCode::Esc,
    ] {
        reader_tx
            .send(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
            .expect("the loop holds the reader");
    }
    // The closed channel is how the loop learns the session ended; every
    // queued event is drained before it does.
    drop(reader_tx);
    run(&mut app, &reader, &signal, &termination, &mut writer, None)
        .expect("the loop ends cleanly");
    assert!(
        app.sessions.current.run.is_cancelling(),
        "the Esc should cancel the run the Enter started"
    );
    assert_eq!(
        app.sessions.current.last_run_input.as_deref(),
        Some("hi"),
        "the submitted draft is kept so the interrupted turn can be restored"
    );
    drop(sender);
}

/// Everything the test backend holds, one line per row.
fn painted(backend: &TestBackend) -> String {
    let buffer = backend.buffer();
    let area = buffer.area;
    let mut text = String::new();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            text.push_str(buffer[(x, y)].symbol());
        }
        text.push('\n');
    }
    text
}

/// A canvas with no cells publishes no frame; the same writer over a canvas
/// with cells paints the draft and publishes the composer cursor. The draw
/// call is the single size read, so a canvas that reports no cells draws
/// nothing rather than failing a probe first.
#[test]
fn test_empty_canvas_skips_draw() {
    let mut app = working_app();
    let mut empty = Terminal::new(TestBackend::new(0, 0)).expect("a zero-area terminal");
    TerminalWriter::new(&mut empty)
        .write_frame(&mut app)
        .expect("an empty canvas renders nothing");
    assert_eq!(
        app.ui.frame.feedback.native_cursor_position.get(),
        None,
        "no frame is published for a canvas with no cells"
    );
    assert_eq!(
        empty.backend().buffer().area.area(),
        0,
        "nothing was painted into a zero-area canvas"
    );

    app.ui.input.editor.set("hello".to_string());
    let mut full = Terminal::new(TestBackend::new(80, 24)).expect("a normal terminal");
    TerminalWriter::new(&mut full)
        .write_frame(&mut app)
        .expect("a normal canvas draws");
    assert!(
        painted(full.backend()).contains("hello"),
        "the draft reaches the canvas that has cells"
    );
    assert!(
        app.ui.frame.feedback.native_cursor_position.get().is_some(),
        "a drawn frame publishes the composer cursor"
    );
}

/// The bracket placement uses the frame stream of the backends the session
/// drives, which are writers: the begin marker is written before the frame
/// bytes and the end marker after them, on the one stream the frame uses.
/// The run loop writes the markers only for a terminal that accepted
/// synchronized output; the placement is exercised here directly because
/// the test environment's terminal reports none.
#[test]
fn test_bracket_placement_writes_stream() {
    let shared = Stream::default();
    let backend = CrosstermBackend::new(shared.clone());
    let mut terminal = fixed_terminal(backend);
    let mut app = working_app();
    app.ui.input.editor.set("hello".to_string());
    let mut writer = TerminalWriter::new(&mut terminal);
    writer
        .place_ahead(SYNC_BEGIN)
        .expect("the begin marker is written to the stream");
    writer.write_frame(&mut app).expect("frame");
    writer
        .place_behind(SYNC_END)
        .expect("the end marker is written to the stream");
    Write::flush(terminal.backend_mut()).expect("the stream flushes");
    let bytes = shared.take();
    assert!(
        bytes.starts_with(SYNC_BEGIN),
        "the begin marker is written before the frame bytes: {bytes:?}"
    );
    assert!(
        bytes.ends_with(SYNC_END),
        "the end marker is written after the frame bytes: {bytes:?}"
    );
    assert!(
        app.ui.frame.feedback.native_cursor_position.get().is_some(),
        "a drawn frame publishes the composer cursor"
    );
}

/// A byte sink the test shares with the backend, so the stream a frame
/// writes is the stream the assertion reads.
#[derive(Default, Clone)]
struct Stream(Arc<Mutex<Vec<u8>>>);

/// A crossterm terminal pinned to a fixed canvas, so the test never asks the
/// host terminal for a size: a constructor without a fixed viewport probes
/// the controlling terminal, which a headless run lacks.
fn fixed_terminal<B: Backend>(backend: B) -> Terminal<B> {
    Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
        },
    )
    .expect("a fixed terminal needs no size probe")
}

impl Stream {
    /// The bytes written so far, taken out.
    fn take(&self) -> Vec<u8> {
        take(&mut *self.0.lock().expect("stream"))
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut inner = self.0.lock().expect("stream");
        inner.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The bracketed writer forwards the frame to the writer it wraps and the
/// markers to the placement the stream owns: one wrapped frame draws, and
/// the markers a bracketed frame carries are written to the same stream in order.
#[test]
fn test_bracketed_writer_forwards() {
    let shared = Stream::default();
    let backend = CrosstermBackend::new(shared.clone());
    let mut terminal = fixed_terminal(backend);
    let mut app = working_app();
    app.ui.input.editor.set("hello".to_string());
    {
        let mut writer = TerminalWriter::new(&mut terminal);
        let mut bracketed = BracketedWriter::new(&mut writer);
        bracketed
            .write_ahead(SYNC_BEGIN)
            .expect("the marker forwards");
        bracketed.write_frame(&mut app).expect("frame forwards");
        bracketed
            .write_behind(SYNC_END)
            .expect("the marker forwards");
    }
    assert!(
        app.ui.frame.feedback.native_cursor_position.get().is_some(),
        "the wrapped frame draws through the bracketed writer"
    );
    let bytes = shared.take();
    assert!(
        bytes.starts_with(SYNC_BEGIN) && bytes.ends_with(SYNC_END),
        "the markers are written to the stream in order: {bytes:?}"
    );
}

/// A session waiting for the model wakes for many reasons that change nothing
/// on screen. The spinner advances on its own cadence, so a wake inside that
/// cadence asks for no frame and the boundary does; a pane that only polls the
/// server needs the wake but draws nothing until the answer lands.
#[test]
fn test_animation_follows_cadence() {
    let mut app = working_app();
    assert!(!wake_needed(&app), "an idle session wakes for nothing");
    app.start_run_for_test(0);
    assert!(wake_needed(&app), "a run in flight is live");

    let now = Instant::now();
    assert!(
        animation_due(&app, None, now),
        "the first animation frame is due at once"
    );
    assert!(
        !animation_due(&app, Some(now), now + Duration::from_millis(10)),
        "a wake inside the cadence redraws nothing"
    );
    assert!(
        animation_due(&app, Some(now), now + ANIMATION_INTERVAL),
        "the cadence boundary redraws"
    );

    let mut polling = working_app();
    polling.ui.navigation.pane = Pane::Tasks;
    assert!(
        wake_needed(&polling),
        "the tasks poll keeps the loop waking"
    );
    assert!(
        !animation_due(&polling, Some(now), now + ANIMATION_INTERVAL),
        "a pane that only polls draws no frame on the cadence"
    );
}

/// A live state that draws nothing on the cadence still has to wake the loop,
/// and its wait is the full interval: pacing it by a paint it never caused
/// would leave a zero wait, and a zero wait turns the loop into a spin.
#[test]
fn test_live_state_waits_interval() {
    let mut app = working_app();
    app.ui.notifications.add(Notification::immediate(
        "cadence-wait",
        NotifKind::text("copied"),
        Duration::from_secs(8),
    ));
    assert!(wake_needed(&app), "a notice keeps the loop waking");
    let now = Instant::now();
    let clock = FrameClock::default();
    let waited = wait_timeout(
        &app,
        &clock,
        false,
        Some(now - Duration::from_secs(1)),
        None,
        now,
    );
    assert!(
        waited.is_some_and(|wait| wait > Duration::ZERO),
        "a notice that never repaints waits a real interval instead of zero"
    );
}

/// A pending resize keeps the loop waiting until its trailing edge even while
/// the frame is dirty, so the resize is never drawn immediately.
#[test]
fn test_resize_deadline_wakes_wait() {
    let app = working_app();
    let now = Instant::now();
    let clock = FrameClock::default();
    let deadline = now + RESIZE_COALESCE_INTERVAL;
    let waited = wait_timeout(&app, &clock, true, None, Some(deadline), now)
        .expect("a pending resize schedules a wake");
    assert_eq!(
        waited, RESIZE_COALESCE_INTERVAL,
        "the pending resize deadline bounds the wait"
    );
}

/// A burst of resize events draws once at the trailing edge, and the loop
/// wakes and draws a final frame after quiet without any further input event.
#[test]
fn test_resize_burst_draws_final() {
    let signal = UiWake::new();
    let (agent_tx, agent_rx) = channel();
    let sender = AgentSender::with_wake(agent_tx, Arc::clone(&signal));
    let (reader_tx, reader_rx) = channel();
    let reader = EventReader::over(reader_rx);
    let termination = TerminationWatch::for_test(false);
    let (drawn_tx, drawn_rx) = channel();
    let mut writer = RecordingWriter::new(drawn_tx);
    let mut app = app_reading(agent_rx);
    let wake = Arc::clone(&signal);
    let pusher = after_first_frame(drawn_rx, move |drawn| {
        let last = Instant::now();
        for (width, height) in [(100, 30), (90, 28), (80, 24), (70, 22)] {
            reader_tx
                .send(Event::Resize(width, height))
                .expect("the loop holds the reader");
        }
        wake.wake();
        let at = drawn
            .recv_timeout(Duration::from_secs(5))
            .expect("the final resize frame draws without another event");
        drop(reader_tx);
        wake.wake();
        (last, at)
    });
    run(&mut app, &reader, &signal, &termination, &mut writer, None)
        .expect("the loop ends cleanly");
    let (last, at) = pusher.join().expect("the pushing thread ends");
    drop(sender);
    assert_eq!(
        writer.frames.len(),
        2,
        "the initial frame and the coalesced resize frame"
    );
    assert!(
        at.saturating_duration_since(last) >= RESIZE_COALESCE_INTERVAL,
        "the final frame waits for the trailing edge: {:?}",
        at.saturating_duration_since(last)
    );
}

/// A resize frame carries the screen clear, cursor placement, reasserted
/// mouse modes, and both synchronized markers in one underlying write.
#[test]
fn test_resize_frame_is_atomic() {
    let sink = RecordingSink::default();
    let (backend, frame) = frame_backend(sink.clone());
    let mut terminal = fixed_terminal(backend);
    let mut app = working_app();
    app.ui.input.editor.set("hello".to_string());
    app.ui.terminal.reassert_mouse_modes = true;
    let mut writer = TerminalWriter::with_completion(&mut terminal, frame);
    writer
        .place_ahead(SYNC_BEGIN)
        .expect("the begin marker stages");
    writer
        .terminal
        .backend_mut()
        .clear_region(ClearType::All)
        .expect("the resize clear stages");
    writer.write_frame(&mut app).expect("the frame stages");
    writer
        .place_behind(SYNC_END)
        .expect("the end marker stages");
    writer.finish_frame().expect("the frame commits");
    let (cursor_x, cursor_y) = app
        .ui
        .frame
        .feedback
        .native_cursor_position
        .get()
        .expect("the frame publishes a cursor");
    let cursor_escape = format!("\x1b[{};{}H", cursor_y + 1, cursor_x + 1);
    let batches = sink.batches();
    assert_eq!(
        batches.len(),
        1,
        "the whole frame reaches the terminal in one write: {batches:?}"
    );
    assert_eq!(sink.flushes(), 1, "the frame flushes once");
    let bytes = &batches[0];
    assert!(
        bytes.starts_with(SYNC_BEGIN),
        "the begin marker leads the batch: {bytes:?}"
    );
    let clear = bytes
        .windows(4)
        .position(|window| window == b"\x1b[2J")
        .expect("the resize clear stays in the frame");
    let cursor = bytes
        .windows(cursor_escape.len())
        .position(|window| window == cursor_escape.as_bytes())
        .expect("the cursor placement stays in the frame");
    let mouse = bytes
        .windows(MOUSE_MODES.len())
        .position(|window| window == MOUSE_MODES)
        .expect("the mouse modes stay in the frame");
    let end = bytes
        .windows(SYNC_END.len())
        .position(|window| window == SYNC_END)
        .expect("the end marker closes the frame");
    assert!(
        clear < cursor && cursor < mouse && mouse < end,
        "clear, cursor, mouse modes, and end marker keep order: {clear} {cursor} {mouse} {end}"
    );
    assert_eq!(
        end + SYNC_END.len(),
        bytes.len(),
        "nothing follows the end marker"
    );
}

/// A terminal that rejects synchronized markers still commits its staged
/// frame through the explicit end-of-frame call.
#[test]
fn test_unbracketed_frame_commits() {
    let sink = RecordingSink::default();
    let (backend, frame) = frame_backend(sink.clone());
    let mut terminal = fixed_terminal(backend);
    let mut app = working_app();
    app.ui.input.editor.set("hello".to_string());
    let mut writer = TerminalWriter::with_completion(&mut terminal, frame);
    let mut bracketed = BracketedWriter::new(&mut writer);
    bracketed.write_frame(&mut app).expect("the frame stages");
    bracketed.finish_frame().expect("the frame commits");
    let batches = sink.batches();
    assert_eq!(
        batches.len(),
        1,
        "the unbracketed frame reaches the terminal in one write: {batches:?}"
    );
    assert_eq!(sink.flushes(), 1, "the unbracketed frame flushes once");
    let bytes = &batches[0];
    assert!(
        !bytes.starts_with(SYNC_BEGIN) && !bytes.ends_with(SYNC_END),
        "the unbracketed frame carries no synchronized markers: {bytes:?}"
    );
    assert!(
        bytes.windows(5).any(|window| window == b"hello"),
        "the drawn text reaches the terminal: {bytes:?}"
    );
}
