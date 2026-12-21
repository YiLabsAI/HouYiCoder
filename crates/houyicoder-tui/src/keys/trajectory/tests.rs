//! /trajectory pane list paging: PageUp and PageDown move the list cursor a
//! screenful, widening toward older or newer history at the boundary. Left
//! and Right use the same step, with the drawn visible row count when known.

use std::sync::Arc;
use std::sync::Mutex;

use crate::test_harness::key;
use crossterm::event::KeyCode;

use super::handle;
use crate::state::{App, Pane, TrajectoryDrill, TrajectoryTurnKey};
use crate::test_harness::working_app;
use crate::view::trajectory_pane::state::RecordFilter;
use crate::view::trajectory_pane::{
    RecordOutcome, SessionTiming, TrajectoryDetailState, TrajectoryDetailView, TrajectoryLog,
    TrajectoryRecord, TrajectoryRecordKind, TrajectoryRow, TrajectoryTurn, TrajectoryView,
};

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
    app.ui.panes.trajectory.set_level(0);
    app.ui.panes.trajectory.set_list_len(rows);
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
    app.ui.panes.trajectory.set_cursor(20);
    assert!(handle(&mut app, key(KeyCode::PageUp)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        10,
        "a page moves the cursor up a fixed ten rows"
    );
    assert_eq!(reads.lock().expect("reads").older, 0, "not at the top yet");

    // From near the top a page reaches row zero and widens the window.
    app.ui.panes.trajectory.set_cursor(5);
    assert!(handle(&mut app, key(KeyCode::PageUp)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 0);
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
    app.ui.panes.trajectory.set_cursor(20);
    assert!(handle(&mut app, key(KeyCode::PageDown)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        30,
        "a page moves down ten rows"
    );
    assert_eq!(reads.lock().expect("reads").newer, 0, "not at the last row");

    // From near the last row a page reaches it and reads newer turns.
    app.ui.panes.trajectory.set_cursor(45);
    assert!(handle(&mut app, key(KeyCode::PageDown)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        49,
        "clamps to the last row"
    );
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
    app.ui.panes.trajectory.set_cursor(49);
    assert!(handle(&mut app, key(KeyCode::PageDown)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 49);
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
    app.ui.panes.trajectory.set_cursor(49);
    assert!(handle(&mut app, key(KeyCode::Down)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        49,
        "stays on the last row"
    );
    assert_eq!(
        reads.lock().expect("reads").newer,
        1,
        "a Down at the last row with newer hidden reads toward the tail"
    );
}

struct DetailScriptLog {
    key: TrajectoryTurnKey,
    detail: TrajectoryDetailView,
}

impl TrajectoryLog for DetailScriptLog {
    fn trajectory(&self) -> Arc<TrajectoryView> {
        Arc::new(TrajectoryView {
            rows: vec![TrajectoryRow::Turn(TrajectoryTurn {
                n: 1,
                key: self.key.clone(),
                boundary_before: Vec::new(),
                compactions: Vec::new(),
                title: "ask".into(),
                tokens_in: None,
                tokens_out: None,
                cache_read: None,
                cache_write: None,
                usage_provenance: Default::default(),
                model_chain: Vec::new(),
                models: Vec::new(),
                efforts: Vec::new(),
                reasoning_tokens: None,
                reasoning_ms: None,
                tool_count: self.detail.records.len(),
                tool_fail: 0,
                retries: 0,
                duration_ms: 1000,
                success: false,
            })],
            total_turns: 1,
            ..TrajectoryView::default()
        })
    }
    fn load_older(&self) {}
    fn load_newer(&self) {}
    fn load_earliest(&self) {}
    fn return_to_tail(&self) {}
    fn request_detail(&self, _drill: &TrajectoryDrill) {}
    fn detail(&self, _key: &TrajectoryTurnKey) -> Arc<TrajectoryDetailView> {
        Arc::new(self.detail.clone())
    }
}

fn sample_l1_app() -> App {
    let key = TrajectoryTurnKey::from_opening_event("turn-1");
    let mut records = Vec::new();
    for i in 0..10 {
        let failed = i == 3 || i == 7;
        records.push(TrajectoryRecord {
            kind: TrajectoryRecordKind::Tool,
            name: Some("bash".into()),
            ordinal: (i + 1) as u32,
            summary: format!("cmd {i}"),
            start_ms: (i as u64) * 100,
            duration_ms: if i == 5 { 12_000 } else { 20 },
            duration_measured: true,
            outcome: if failed {
                RecordOutcome::Failed
            } else {
                RecordOutcome::Ok
            },
            thinking: None,
            input: None,
            output: None,
            usage: None,
            timing: None,
            retries: 0,
            model_switch_from: None,
            storage: None,
            body_deferred: false,
            failures: usize::from(failed),
            child_delegation: None,
        });
    }
    let mut app = working_app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.ui.panes.trajectory.set_level(1);
    app.ui.panes.trajectory.set_list_len(10);
    app.ui.panes.trajectory.set_drill(TrajectoryDrill {
        key: key.clone(),
        number: 1,
        history_generation: 0,
    });
    let log = Arc::new(DetailScriptLog {
        key,
        detail: TrajectoryDetailView {
            state: TrajectoryDetailState::Ready,
            turn: None,
            records,
            truncated: false,
        },
    });
    app.sessions.persistence.trajectory_log = Some(log);
    app
}

#[test]
fn test_tab_keeps_selection() {
    let mut app = sample_l1_app();
    app.ui.panes.trajectory.set_cursor(2);
    assert!(handle(&mut app, key(KeyCode::Tab)));
    assert_eq!(
        app.ui.panes.trajectory.record_filter(),
        RecordFilter::Failed
    );
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        0,
        "anchors onto fail at index 3"
    );
    assert!(handle(&mut app, key(KeyCode::Down)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        1,
        "moves to second fail at index 7"
    );

    assert!(handle(&mut app, key(KeyCode::BackTab)));
    assert_eq!(app.ui.panes.trajectory.record_filter(), RecordFilter::All);
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        7,
        "returning to All keeps cursor on the second failure"
    );

    assert!(handle(&mut app, key(KeyCode::Tab)));
    assert_eq!(
        app.ui.panes.trajectory.record_filter(),
        RecordFilter::Failed
    );
    assert!(handle(&mut app, key(KeyCode::Tab)));
    assert_eq!(app.ui.panes.trajectory.record_filter(), RecordFilter::Slow);
    assert!(handle(&mut app, key(KeyCode::Tab)));
    assert_eq!(app.ui.panes.trajectory.record_filter(), RecordFilter::All);
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        5,
        "anchors onto slow record 5"
    );
}

#[test]
fn test_arrow_pages_turn_list() {
    let (mut app, reads) = trajectory_app(50, 3);
    app.ui.panes.trajectory.set_cursor(20);
    assert!(handle(&mut app, key(KeyCode::Left)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        10,
        "Left pages up ten rows"
    );
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        20,
        "Right pages down ten rows"
    );
    assert_eq!(reads.lock().expect("reads").older, 0);

    app.ui.panes.trajectory.set_cursor(5);
    assert!(handle(&mut app, key(KeyCode::Left)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 0);
    assert_eq!(
        reads.lock().expect("reads").older,
        1,
        "reaching the top asks for older turns"
    );

    app.ui.panes.trajectory.set_cursor(46);
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 49);
    assert_eq!(
        reads.lock().expect("reads").newer,
        1,
        "reaching the bottom asks for newer turns"
    );
}

#[test]
fn test_arrows_use_drawn_rows() {
    let (mut app, _) = trajectory_app(50, 0);
    app.ui.panes.trajectory.set_visible_rows(4);
    app.ui.panes.trajectory.set_cursor(10);
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        14,
        "Right steps one drawn screen"
    );
    assert!(handle(&mut app, key(KeyCode::Left)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        10,
        "Left returns one screen"
    );
}

#[test]
fn test_arrow_pages_detail() {
    let mut app = sample_l1_app();
    app.ui.panes.trajectory.set_visible_rows(3);
    app.ui.panes.trajectory.set_cursor(0);
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 3);
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 6);
    assert!(handle(&mut app, key(KeyCode::Left)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 3);
    app.ui.panes.trajectory.set_cursor(9);
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        9,
        "paging clamps at the last row"
    );

    app.ui
        .panes
        .trajectory
        .set_record_filter(RecordFilter::Failed);
    app.ui.panes.trajectory.set_list_len(2);
    app.ui.panes.trajectory.set_cursor(0);
    app.ui.panes.trajectory.set_visible_rows(1);
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        1,
        "paging follows the visible filtered rows"
    );
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 1);
    assert!(handle(&mut app, key(KeyCode::Left)));
    assert_eq!(app.ui.panes.trajectory.cursor(), 0);
}

#[test]
fn test_detail_step_keeps_cursor() {
    let mut app = sample_l1_app();
    app.ui.panes.trajectory.set_cursor(0);
    assert!(handle(&mut app, key(KeyCode::Enter)));
    assert_eq!(app.ui.panes.trajectory.level(), 2);
    app.ui.panes.trajectory.set_detail_max_offset(20);
    app.ui.panes.trajectory.scroll_detail(5);
    assert_eq!(app.ui.panes.trajectory.detail_offset(), 5);

    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(app.ui.panes.trajectory.detail_record(), Some(1));
    assert_eq!(app.ui.panes.trajectory.cursor(), 1);
    assert_eq!(
        app.ui.panes.trajectory.detail_offset(),
        0,
        "stepping to a record starts at its top"
    );
    assert!(handle(&mut app, key(KeyCode::Left)));
    assert_eq!(app.ui.panes.trajectory.detail_record(), Some(0));
    assert_eq!(app.ui.panes.trajectory.cursor(), 0);
    assert!(handle(&mut app, key(KeyCode::Left)));
    assert_eq!(app.ui.panes.trajectory.detail_record(), Some(0));

    app.ui
        .panes
        .trajectory
        .set_record_filter(RecordFilter::Failed);
    app.ui.panes.trajectory.set_detail_record(Some(3));
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(app.ui.panes.trajectory.detail_record(), Some(7));
    assert_eq!(app.ui.panes.trajectory.cursor(), 1);
    assert!(handle(&mut app, key(KeyCode::Right)));
    assert_eq!(app.ui.panes.trajectory.detail_record(), Some(7));
    assert_eq!(app.ui.panes.trajectory.cursor(), 1);
    assert!(handle(&mut app, key(KeyCode::Esc)));
    assert_eq!(app.ui.panes.trajectory.level(), 1);
    assert_eq!(
        app.ui.panes.trajectory.cursor(),
        1,
        "Esc returns to the record that was just read"
    );
    assert_eq!(app.ui.panes.trajectory.detail_record(), None);
}
