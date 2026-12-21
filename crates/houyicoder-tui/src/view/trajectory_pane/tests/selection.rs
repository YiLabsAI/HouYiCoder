//! Window-slide and selection tests for the trajectory pane: what happens to
//! the loaded window and to the turn the user is on when a page arrives.

use super::super::list;
use super::super::*;
use super::fixtures::{detail_of_all, record_of, selected_number, window_view};
use crate::composition::app;
use crate::keys::handle_working;
use crate::state::Pane;
use crate::view::working;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::SlashCommand;
use ratatui::layout::Rect;
use ratatui::{Terminal, backend::TestBackend};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A TrajectoryLog that serves a scripted sequence of views and counts the
/// window moves it was asked for, so a test can drive the cursor across a
/// window change without a disk or a worker.
struct ScriptedLog {
    views: Mutex<VecDeque<TrajectoryView>>,
    earliest: AtomicUsize,
    older: AtomicUsize,
    newer: AtomicUsize,
    tail: AtomicUsize,
    /// What a drill is answered with, when the test sets one.
    detail: Mutex<Option<TrajectoryDetailView>>,
}

impl ScriptedLog {
    fn new(views: Vec<TrajectoryView>) -> Self {
        Self {
            views: Mutex::new(views.into()),
            earliest: AtomicUsize::new(0),
            older: AtomicUsize::new(0),
            newer: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            detail: Mutex::new(None),
        }
    }

    /// Answer drills with these records from now on.
    fn set_detail(&self, detail: TrajectoryDetailView) {
        *self.detail.lock().unwrap() = Some(detail);
    }

    /// Move to the next scripted view; the last one is served from then on.
    fn advance(&self) {
        let mut views = self.views.lock().unwrap();
        if views.len() > 1 {
            views.pop_front();
        }
    }
}

impl TrajectoryLog for ScriptedLog {
    fn trajectory(&self) -> Arc<TrajectoryView> {
        let views = self.views.lock().unwrap();
        Arc::new(
            views
                .front()
                .cloned()
                .unwrap_or_else(|| window_view(1, 0, 0, 1)),
        )
    }

    fn load_older(&self) {
        self.older.fetch_add(1, Ordering::Relaxed);
    }

    fn load_newer(&self) {
        self.newer.fetch_add(1, Ordering::Relaxed);
    }

    fn load_earliest(&self) {
        self.earliest.fetch_add(1, Ordering::Relaxed);
    }

    fn return_to_tail(&self) {
        self.tail.fetch_add(1, Ordering::Relaxed);
    }

    fn request_detail(&self, _drill: &TrajectoryDrill) {}

    fn detail(&self, _key: &TrajectoryTurnKey) -> Arc<TrajectoryDetailView> {
        Arc::new(self.detail.lock().unwrap().clone().unwrap_or_default())
    }
}

/// The cursor is a position in a window that slides, so it cannot be the
/// selection: after a page arrives the same index names a different turn. The
/// selection is the turn number, and the row is found from it again.
#[test]
fn test_cursor_restored_by_turn() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(401, 500, 500, 1),
        window_view(301, 500, 500, 1),
    ]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();

    // The user is on turn 401 when the walk back starts.
    app.ui.panes.trajectory.set_cursor(0);
    app.ui.panes.trajectory.select(401, 1);
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(app.ui.panes.trajectory.cursor(), 0, "401 is the first row");

    // The older page lands, growing the window behind the selection.
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        100,
        "the cursor follows the turn, not the row index"
    );
    let view = log.trajectory();
    match &view.rows[app.ui.panes.trajectory.cursor()] {
        TrajectoryRow::Turn(turn) => assert_eq!(turn.n, 401, "still the same turn"),
        _ => panic!("the cursor sits on a turn row"),
    }
}

/// Opening the pane follows the newest turn even when its page is still on
/// its way: the selection is the newest turn number, so the cursor moves onto
/// it once the page lands instead of staying on the row the older window ended
/// at.
#[test]
fn test_open_again_follows_tail() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(1, 6, 7, 1),
        window_view(1, 7, 7, 1),
    ]));
    let mut app = app();
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();

    app.run_command(SlashCommand::Trajectory);
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        5,
        "the row in hand ends at the older turn"
    );

    // The tail page lands with the newest turn in it.
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        6,
        "the cursor follows the turn"
    );
    assert_eq!(
        selected_number(&app),
        Some(7),
        "the newest turn is selected"
    );
    assert_eq!(
        log.tail.load(Ordering::Relaxed),
        1,
        "opening the pane returns the window to the tail"
    );
}

/// A turn that opens while the pane is following the tail moves the selection
/// on the next draw, and the rendered cursor sits on it. The first turn of an
/// empty session follows the same way.
#[test]
fn test_draw_follows_new_turn() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(1, 3, 3, 1),
        window_view(1, 4, 4, 1),
        window_view(1, 5, 5, 1),
    ]));
    let mut tail = app();
    tail.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    tail.run_command(SlashCommand::Trajectory);
    terminal
        .draw(|f| {
            working::draw(f, &tail);
        })
        .unwrap();
    assert_eq!(selected_number(&tail), Some(3));
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &tail);
        })
        .unwrap();
    assert_eq!(
        selected_number(&tail),
        Some(4),
        "the selection follows the turn that opened"
    );
    let marked = marked_line(&screen_text(&terminal))
        .map(str::to_string)
        .expect("a marked row");
    assert!(
        marked.contains("T4"),
        "the cursor sits on the new turn: {marked}"
    );

    // The reader walks back to turn 2. A turn that opens later must not move
    // the selection or the cursor off it.
    handle_working(&mut tail, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    handle_working(&mut tail, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(selected_number(&tail), Some(2));
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &tail);
        })
        .unwrap();
    assert_eq!(
        selected_number(&tail),
        Some(2),
        "a reader who walked back keeps the turn in view"
    );
    let marked = marked_line(&screen_text(&terminal))
        .map(str::to_string)
        .expect("a marked row");
    assert!(
        marked.contains("T2"),
        "the cursor stays on the turn the reader chose: {marked}"
    );

    let log = Arc::new(ScriptedLog::new(vec![
        window_view(1, 0, 0, 1),
        window_view(1, 1, 1, 1),
    ]));
    let mut empty = app();
    empty.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    empty.run_command(SlashCommand::Trajectory);
    terminal
        .draw(|f| {
            working::draw(f, &empty);
        })
        .unwrap();
    assert_eq!(selected_number(&empty), None);
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &empty);
        })
        .unwrap();
    assert_eq!(
        selected_number(&empty),
        Some(1),
        "the first turn of an empty session is newest"
    );
}

/// Home moves the reader off the tail, so a turn that opens later must not
/// pull the selection back to the newest one.
#[test]
fn test_home_holds_focus() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(1, 3, 3, 1),
        window_view(1, 4, 4, 1),
    ]));
    let mut app = app();
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    app.run_command(SlashCommand::Trajectory);
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    handle_working(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert_eq!(selected_number(&app), Some(1));
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(
        selected_number(&app),
        Some(1),
        "a turn that opens later does not move the reader off the head"
    );
    let marked = marked_line(&screen_text(&terminal))
        .map(str::to_string)
        .expect("a marked row");
    assert!(
        marked.contains("T1"),
        "the cursor stays on the turn the reader chose: {marked}"
    );
}

/// A turn that opens while the reader is inside an older turn's detail does
/// not move the selection when they return to the list.
#[test]
fn test_drill_holds_focus() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(1, 3, 3, 1),
        window_view(1, 4, 4, 1),
        window_view(1, 5, 5, 1),
    ]));
    let mut app = app();
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    app.run_command(SlashCommand::Trajectory);
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(selected_number(&app), Some(3));
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(app.ui.panes.trajectory.level(), 1);
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(
        selected_number(&app),
        Some(3),
        "the drilled turn stays selected after newer turns arrive"
    );
    let marked = marked_line(&screen_text(&terminal))
        .map(str::to_string)
        .expect("a marked row");
    assert!(
        marked.contains("T3"),
        "the cursor returns to the drilled turn: {marked}"
    );
}

/// A session with no turn has none to name: opening the pane must not select
/// turn zero, which is not a turn.
#[test]
fn test_open_empty_clears_selection() {
    let log = Arc::new(ScriptedLog::new(vec![window_view(1, 0, 0, 1)]));
    let mut app = app();
    app.sessions.persistence.trajectory_log = Some(log.clone());
    app.run_command(SlashCommand::Trajectory);
    assert_eq!(selected_number(&app), None);
}

/// Home and End move the window, not just the cursor: the first and last rows
/// of a sliding window are not the session's first and last turns.
#[test]
fn test_home_end_move_window() {
    let log = Arc::new(ScriptedLog::new(vec![window_view(401, 500, 500, 1)]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    handle_working(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert_eq!(
        log.earliest.load(Ordering::Relaxed),
        1,
        "Home reads the head"
    );
    assert_eq!(selected_number(&app), Some(1));
    assert_eq!(app.ui.panes.trajectory.cursor(), 0);

    handle_working(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    assert_eq!(log.tail.load(Ordering::Relaxed), 1, "End reads the tail");
    assert_eq!(
        selected_number(&app),
        Some(500),
        "End selects the session's newest turn"
    );
}

/// The header states the session's turn count only. The loaded-window paging
/// counts behind the list are an internal detail. Showing them made the number
/// flicker as the user scrolled, so the header names no unloaded end even when
/// one is hidden.
#[test]
fn test_header_shows_count_only() {
    let view = window_view(301, 400, 500, 1);
    let (header, _, _, _) =
        list::draw_turn_list(&TrajectoryPaneState::default(), &view, 0, Rect::ZERO);
    let text: String = header
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
        .collect();
    assert!(text.contains("500 turns"), "{text}");
    assert!(!text.contains("not loaded"), "{text}");
    // With nothing hidden the label is the same count.
    let whole = window_view(1, 20, 20, 1);
    let (header, _, _, _) =
        list::draw_turn_list(&TrajectoryPaneState::default(), &whole, 0, Rect::ZERO);
    let text: String = header
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
        .collect();
    assert!(text.contains("20 turns"), "{text}");
    assert!(!text.contains("not loaded"), "{text}");
}

/// At L1 the L0 selection is not the pane's business: a move there must not
/// rewrite which turn the turn list will return to.
#[test]
fn test_level1_move_keeps_selection() {
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.ui.panes.trajectory.set_level(1);
    app.ui.panes.trajectory.select(7, 1);
    app.ui.panes.trajectory.set_list_len(3);
    handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        selected_number(&app),
        Some(7),
        "an L1 move is not the L0 selection"
    );
}

/// A clear starts a new history whose turn numbers begin again, so a selection
/// from the old one must not be restored onto a turn it does not name.
#[test]
fn test_selection_dropped_across_history() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(1, 100, 100, 1),
        window_view(1, 100, 100, 2),
    ]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();

    // The user selected turn 80 of the first history.
    app.ui.panes.trajectory.select(80, 1);
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(app.ui.panes.trajectory.cursor(), 79, "the row of turn 80");

    // The pane reads a window of the same numbers, but of a new history, and
    // the cursor sits where the user left it.
    app.ui.panes.trajectory.set_cursor(0);
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(
        selected_number(&app),
        None,
        "a selection from another history is dropped"
    );
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        0,
        "and it does not drag the cursor to a turn it does not name"
    );
}

/// At the record levels Home and End stay the ends of the list in hand: moving
/// the window there would re-point the drilled turn under the drill, and at the
/// event detail there is no list to move in at all.
#[test]
fn test_home_end_stay_local() {
    let log = Arc::new(ScriptedLog::new(vec![window_view(401, 500, 500, 1)]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    app.ui.panes.trajectory.set_level(1);
    app.ui.panes.trajectory.set_list_len(4);

    handle_working(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        3,
        "End is the last record"
    );
    assert_eq!(
        log.tail.load(Ordering::Relaxed),
        0,
        "and the window did not move"
    );

    handle_working(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        0,
        "Home is the first record"
    );
    assert_eq!(
        log.earliest.load(Ordering::Relaxed),
        0,
        "and the window did not move"
    );

    // The record level holds one record: there is no list to move in, so the
    // ends of one are not the ends of the history, and Up/Down scroll the body
    // rather than the cursor. The window is not its to move either.
    app.ui.panes.trajectory.set_level(2);
    app.ui.panes.trajectory.set_cursor(0);
    handle_working(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    handle_working(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        0,
        "the record level does not move the cursor"
    );
    assert_eq!(log.tail.load(Ordering::Relaxed), 0);
    assert_eq!(log.earliest.load(Ordering::Relaxed), 0);
}

/// Leaving the turn detail returns to the turn the drill started from, not to
/// the first row: the drill is a look at one turn, and stepping back must not
/// move the user elsewhere in the history.
#[test]
fn test_esc_restores_turn() {
    let log = Arc::new(ScriptedLog::new(vec![window_view(401, 500, 500, 1)]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    // The user walks to turn 405 and opens it.
    for _ in 0..4 {
        handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(app.ui.panes.trajectory.cursor(), 4);
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.trajectory.level(), 1);
    assert_eq!(selected_number(&app), Some(405), "the drill is about 405");

    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.level(),
        0,
        "Esc returns to the turn list"
    );
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        4,
        "and the cursor is back on the turn it left"
    );
    assert_eq!(selected_number(&app), Some(405));
}

/// Leaving the event detail returns to the record list with the record still
/// selected: the user was looking at one record, not at the top of the list.
#[test]
fn test_esc_keeps_record() {
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.ui.panes.trajectory.set_level(2);
    app.ui.panes.trajectory.set_cursor(3);

    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.level(),
        1,
        "Esc returns to the record list"
    );
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        3,
        "with the record still selected"
    );
}

/// Up at the top of the record list stays there. Only the turn list widens its
/// window, because loading older history while the user is reading one turn
/// would move that turn out from under the drill.
#[test]
fn test_level1_up_keeps_window() {
    let log = Arc::new(ScriptedLog::new(vec![window_view(401, 500, 500, 1)]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    app.ui.panes.trajectory.set_level(1);
    app.ui.panes.trajectory.set_list_len(4);
    app.ui.panes.trajectory.set_cursor(0);

    handle_working(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        0,
        "the top of the record list"
    );
    assert_eq!(
        log.older.load(Ordering::Relaxed),
        0,
        "and the window did not load behind the drill"
    );

    // At the turn list the same key does widen the window.
    app.ui.panes.trajectory.set_level(0);
    handle_working(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(
        log.older.load(Ordering::Relaxed),
        1,
        "the turn list loads the older page"
    );
}

/// The selected row marker under the active glyph grade.
fn marked_line(text: &str) -> Option<&str> {
    let cursor = detect_glyph_set().timeline_cursor();
    text.lines().find(|line| line.contains(cursor))
}

/// The pane's rendered screen text, cells joined row by row.
fn screen_text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let width = buffer.area().width as usize;
    let mut out = String::new();
    for (i, cell) in buffer.content().iter().enumerate() {
        if i > 0 && i % width == 0 {
            out.push('\n');
        }
        out.push_str(cell.symbol());
    }
    out
}

/// The drill follows the turn it named, not the row index it had: a page that
/// arrives while the user reads one turn must not swap the turn under them, and
/// leaving the detail must return to that same turn.
#[test]
fn test_esc_survives_window_move() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(401, 500, 500, 1),
        window_view(402, 501, 501, 1),
    ]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    for _ in 0..4 {
        handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(selected_number(&app), Some(405));

    // The tail page refreshes under the drill while the user reads it.
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    let screen = screen_text(&terminal);
    assert!(
        screen.contains("T405"),
        "the drill still shows the turn it named: {screen}"
    );

    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    assert_eq!(
        app.ui.panes.trajectory.level(),
        0,
        "Esc returns to the turn list"
    );
    assert_eq!(
        selected_number(&app),
        Some(405),
        "and the turn it named is not rewritten by the moved window"
    );
    let view = log.trajectory();
    match &view.rows[app.ui.panes.trajectory.cursor()] {
        TrajectoryRow::Turn(turn) => assert_eq!(
            turn.n, 405,
            "the cursor sits on the turn the drill was about"
        ),
        _ => panic!("the cursor sits on a turn row"),
    }
}

/// A background row is not a turn, so moving onto one drops the turn selection
/// rather than leaving a page free to restore the cursor onto it.
#[test]
fn test_bg_row_clears_selection() {
    let mut view = window_view(401, 403, 500, 1);
    view.rows.push(TrajectoryRow::Bg(TrajectoryBg {
        kind: "hook".into(),
        summary: "denied".into(),
        duration_ms: 5,
    }));
    let log = Arc::new(ScriptedLog::new(vec![view]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(80, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(selected_number(&app), Some(402), "a turn is selected");
    for _ in 0..2 {
        handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    assert_eq!(app.ui.panes.trajectory.cursor(), 3, "the background row");
    assert_eq!(
        selected_number(&app),
        None,
        "moving onto it drops the turn selection"
    );
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.trajectory.level(), 1);
    assert!(
        app.ui.panes.trajectory.drill().is_none(),
        "a background row has no turn to drill"
    );
    assert!(
        !app.ui.panes.trajectory.follow_tail(),
        "a background row is not the tail"
    );
}

/// The pane opens asking for its last row, and the first page may not have
/// landed yet. A key before that render must not overflow the cursor: there is
/// no row to clamp it against until the window arrives.
#[test]
fn test_down_before_first_page() {
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    // What opening the pane leaves behind: no rows loaded yet.
    app.ui.panes.trajectory.set_cursor(usize::MAX);
    app.ui.panes.trajectory.set_list_len(0);

    handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        0,
        "the cursor stays on a real row"
    );
    handle_working(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.ui.panes.trajectory.cursor(), 0);
}

/// A turn the drill named can leave the window: the window moves past it, and
/// the index the drill froze then names another turn. Rendering that turn as
/// this one would present a different turn's detail as the user's.
#[test]
fn test_drill_gone_when_evicted() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(401, 500, 500, 1),
        window_view(402, 501, 501, 1),
    ]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    // The user opens the oldest turn of the window.
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(selected_number(&app), Some(401));
    // The window moves past it.
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    let screen = screen_text(&terminal);
    assert!(
        !screen.contains("T402"),
        "the drill does not render the turn its old index names now: {screen}"
    );
    assert!(
        screen.contains("no longer loaded"),
        "and it says why it is empty: {screen}"
    );
}

/// A clear starts a new history whose turn numbers begin again, so a drill made
/// in the old one must not resolve onto a turn of the new one that shares the
/// number.
#[test]
fn test_drill_drops_across_history() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(1, 10, 10, 1),
        window_view(1, 10, 10, 2),
    ]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    for _ in 0..4 {
        handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(selected_number(&app), Some(5));

    // The history is cleared under the drill and the new one numbers its turns
    // from the start.
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();
    let screen = screen_text(&terminal);
    assert!(
        !screen.contains("T5"),
        "the drill does not resolve onto the new history's turn 5: {screen}"
    );
    assert!(
        screen.contains("no longer loaded"),
        "and it says why it is empty: {screen}"
    );
}

/// The drill holds the turn's durable key, not the row it sat on, and stepping
/// back drops it: the key is what a detail read is asked for by, so it must not
/// outlive the drill.
#[test]
fn test_drill_holds_key() {
    let log = Arc::new(ScriptedLog::new(vec![window_view(401, 500, 500, 1)]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    for _ in 0..2 {
        handle_working(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    }
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let drill = app.ui.panes.trajectory.drill().expect("a drill");
    assert_eq!(drill.key.as_str(), "t403", "the key of the row it opened");
    assert_eq!(drill.history_generation, 1);

    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.ui.panes.trajectory.drill(),
        None,
        "stepping back drops the drill"
    );
}

/// Once the records are in hand the drill renders from them: a window that
/// moves past the turn does not take the detail with it, and the pane does not
/// fall back to saying the turn is gone.
#[test]
fn test_drill_survives_eviction() {
    let log = Arc::new(ScriptedLog::new(vec![
        window_view(401, 500, 500, 1),
        window_view(402, 501, 501, 1),
    ]));
    log.set_detail(detail_of_all(vec![record_of(
        TrajectoryRecordKind::Tool,
        None,
    )]));
    let mut app = app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(log.clone());
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    // The user opens the oldest turn of the window, then the window moves past
    // it.
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    log.advance();
    terminal
        .draw(|f| {
            working::draw(f, &app);
        })
        .unwrap();

    let screen = screen_text(&terminal);
    assert!(
        screen.contains("preview"),
        "the drill renders the records it read: {screen}"
    );
    assert!(
        !screen.contains("no longer loaded"),
        "and does not say the turn is gone while its records are in hand: {screen}"
    );
}
