//! /trajectory pane page-key behavior: PageUp and PageDown move the list
//! cursor a fixed step at the list levels, and widen the window toward the
//! matching end when the cursor reaches it. Down at the last row widens the
//! same way Up at the top does.

use std::sync::Arc;
use std::sync::Mutex;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::handle;
use crate::state::{App, Pane, TrajectoryDrill, TrajectoryTurnKey};
use crate::test_harness::working_app;
use crate::view::trajectory_pane::{
    SessionTiming, TrajectoryDetailView, TrajectoryLog, TrajectoryView,
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// What the pane asked the log to read: which paging intents fired, so a test
/// proves a page key at the end of the window widened it in the right
/// direction rather than only moving a cursor.
#[derive(Default, Clone, Copy)]
struct Reads {
    older: usize,
    newer: usize,
}

/// A stub log whose view reports newer turns hidden, and records each paging
/// call. The pane's key handler reaches the log through the interface, so a
/// test sets this on the app and reads the shared counter after the key.
struct RecordingLog {
    reads: Arc<Mutex<Reads>>,
    newer_hidden: usize,
}

impl TrajectoryLog for RecordingLog {
    fn trajectory(&self) -> Arc<TrajectoryView> {
        Arc::new(TrajectoryView {
            session_id: "stub".into(),
            model: "stub".into(),
            timing: SessionTiming {
                ttft_samples: 0,
                ttft_avg_ms: None,
                ttft_p95_ms: None,
                ttft_p99_ms: None,
                decode_samples: 0,
                decode_tok_per_sec: None,
                model_ms: 0,
                tool_ms: 0,
            },
            newer_hidden: self.newer_hidden,
            ..TrajectoryView::default()
        })
    }

    fn load_older(&self) {
        self.reads.lock().expect("reads").older += 1;
    }
    fn load_newer(&self) {
        self.reads.lock().expect("reads").newer += 1;
    }
    fn load_earliest(&self) {}
    fn return_to_tail(&self) {}
    fn request_detail(&self, _drill: &TrajectoryDrill) {}
    fn detail(&self, _key: &TrajectoryTurnKey) -> Arc<TrajectoryDetailView> {
        Arc::new(TrajectoryDetailView::default())
    }
}

/// A working app with the trajectory pane open at level 0 over a list of rows,
/// connected to a recording log that reports the given newer-hidden count.
fn trajectory_app(rows: usize, newer_hidden: usize) -> (App, Arc<Mutex<Reads>>) {
    let mut app = working_app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.ui.trajectory.set_level(0);
    app.ui.trajectory.set_list_len(rows);
    let reads = Arc::new(Mutex::new(Reads::default()));
    let log = Arc::new(RecordingLog {
        reads: Arc::clone(&reads),
        newer_hidden,
    });
    app.sessions.persistence.trajectory_log = Some(log);
    (app, reads)
}

/// PageUp moves the list cursor up a fixed step rather than to an end, and at
/// the top it asks for older turns the same way the Up key does.
#[test]
fn test_page_up_moves_list() {
    let (mut app, reads) = trajectory_app(50, 0);
    app.ui.trajectory.set_cursor(20);
    assert!(handle(&mut app, key(KeyCode::PageUp)));
    assert_eq!(
        app.ui.trajectory.cursor(),
        10,
        "a page moves the cursor up a fixed ten rows"
    );
    assert_eq!(reads.lock().expect("reads").older, 0, "not at the top yet");

    // From near the top a page reaches row zero and widens the window.
    app.ui.trajectory.set_cursor(5);
    assert!(handle(&mut app, key(KeyCode::PageUp)));
    assert_eq!(app.ui.trajectory.cursor(), 0);
    assert_eq!(
        reads.lock().expect("reads").older,
        1,
        "reaching the top asks for older turns"
    );
}

/// PageDown moves the list cursor down a fixed step, stops at the last loaded
/// row, and only widens toward the tail when newer turns are hidden.
#[test]
fn test_page_down_moves_list() {
    let (mut app, reads) = trajectory_app(50, 3);
    app.ui.trajectory.set_cursor(20);
    assert!(handle(&mut app, key(KeyCode::PageDown)));
    assert_eq!(app.ui.trajectory.cursor(), 30, "a page moves down ten rows");
    assert_eq!(reads.lock().expect("reads").newer, 0, "not at the last row");

    // From near the last row a page reaches it and reads newer turns.
    app.ui.trajectory.set_cursor(45);
    assert!(handle(&mut app, key(KeyCode::PageDown)));
    assert_eq!(app.ui.trajectory.cursor(), 49, "clamps to the last row");
    assert_eq!(
        reads.lock().expect("reads").newer,
        1,
        "reaching the last row with newer hidden reads toward the tail"
    );
}

/// At the last row with nothing newer hidden, a page down reads nothing: the
/// window already shows the tail.
#[test]
fn test_page_down_at_tail() {
    let (mut app, reads) = trajectory_app(50, 0);
    app.ui.trajectory.set_cursor(49);
    assert!(handle(&mut app, key(KeyCode::PageDown)));
    assert_eq!(app.ui.trajectory.cursor(), 49);
    assert_eq!(
        reads.lock().expect("reads").newer,
        0,
        "at the tail there is nothing newer to read"
    );
}

/// Down at the last loaded row widens the window toward newer turns, the same
/// step-at-a-time read Up does at the top; at the tail it reads nothing.
#[test]
fn test_down_pages_newer() {
    let (mut app, reads) = trajectory_app(50, 3);
    app.ui.trajectory.set_cursor(49);
    assert!(handle(&mut app, key(KeyCode::Down)));
    assert_eq!(app.ui.trajectory.cursor(), 49, "stays on the last row");
    assert_eq!(
        reads.lock().expect("reads").newer,
        1,
        "a Down at the last row with newer hidden reads toward the tail"
    );
}
