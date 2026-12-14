//! Lifecycle of the background history read: which events invalidate a running
//! read, what a landed result may still touch, and what clears the record when
//! no result is ever going to come. The fixtures inject the read over a test
//! channel and hold the sender, so the completion order is controlled — no
//! sleeps and no real worker.

use std::sync::mpsc;

use crate::composition;
use crate::records::TranscriptLine;
use crate::state::history_read::{HistoryFingerprint, HistoryReadOutcome, HistoryReadResult};
use crate::state::transcript::DiskFront;
use crate::state::{App, Screen};
use crate::test_harness::render_text;
use crate::transcript::frame::TranscriptFrame;
use crate::transcript::rows::NamedRows;
use houyicoder_protocol::frontend::SlashCommand;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};

fn user_frame(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::UserMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

/// A working app whose resident frame log renders the given number of rows.
/// No byte drain runs (default budget), so the resident front stays at zero.
fn working_app(rows: usize) -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..rows {
        app.sessions
            .current
            .transcript
            .push_frame(user_frame(&format!("resident row {i}")));
    }
    app.rebuild_transcript();
    app
}

fn landed_rows(text: &str, anchor: u64) -> HistoryReadOutcome {
    HistoryReadOutcome::Rows(HistoryReadResult {
        rows: NamedRows::from_lines(vec![TranscriptLine::User(text.into())]),
        anchor,
    })
}

/// Park off the tail and inject a read stamped with the coordinates the apply
/// side re-checks, holding the sender so the test controls when it lands.
fn inject_read(app: &mut App) -> mpsc::Sender<HistoryReadOutcome> {
    // A park names the row it stands on from the rows a draw built, and a
    // frame precedes every key in a running terminal. Without the draw the
    // park keeps following the tail, and the apply side then drops every
    // landed read as unwanted -- the drop tests below would pass for that
    // reason instead of the one they name.
    drop(render_text(app, 80, 24));
    app.park_scroll_at(0);
    let (tx, rx) = mpsc::channel::<HistoryReadOutcome>();
    let front = app.sessions.current.transcript.frame_window_start();
    let disk_front = app.sessions.current.transcript.disk_front();
    drop(
        app.sessions
            .current
            .history_reads
            .dispatch(HistoryFingerprint::new(front, disk_front, None), rx),
    );
    tx
}

/// A clear resets the transcript while a read runs against the old history.
/// The read's rows belong to the archived session: after the reset the view
/// is a fresh history, and a landed result must not prepend into it — the
/// resident front the result was cut against no longer describes anything,
/// even when its number (zero) still matches the rebuilt view.
#[test]
fn test_reset_drops_pending_read() {
    let mut app = working_app(5);
    let tx = inject_read(&mut app);

    app.run_command(SlashCommand::Clear);

    tx.send(landed_rows("archived row", 100)).ok();
    app.pump_history_read();

    assert_eq!(app.sessions.current.transcript.disk_row_count(), 0);
    assert!(
        app.sessions
            .current
            .transcript
            .iter()
            .all(|line| line.render() != "archived row"),
        "a read dispatched before the reset never lands in the cleared view"
    );
}

/// The loop takes the record out to poll it; a clear landing in that window
/// moves the generation on but cannot reach the taken record. Putting it back
/// and polling must still refuse the result: the epoch the record carries no
/// longer matches the owner's, and no rebuilt-view number can fake that match.
#[test]
fn test_clear_stales_held_read() {
    let mut app = working_app(5);
    let tx = inject_read(&mut app);
    let held = app
        .sessions
        .current
        .history_reads
        .take()
        .expect("a read is pending");

    app.run_command(SlashCommand::Clear);
    app.sessions.current.history_reads.put_back(held);

    tx.send(landed_rows("archived row", 100)).ok();
    app.pump_history_read();

    assert_eq!(
        app.sessions.current.transcript.disk_row_count(),
        0,
        "the epoch moved on, so the held record's result does not apply"
    );
}

/// A rewind truncates the newest turn off the tail of the frame log. The
/// pending read belongs to the older history ahead of the resident front,
/// which the rewind does not touch: none of the four apply coordinates move,
/// and the landing stays valid. Pinning this direction too — invalidation
/// must not over-fire and silently lose a read the view still wants.
#[test]
fn test_rewind_spares_older_read() {
    let mut app = working_app(5);
    let tx = inject_read(&mut app);

    app.rewind_to_last_user_input();

    tx.send(landed_rows("older row", 100)).ok();
    app.pump_history_read();

    assert_eq!(
        app.sessions.current.transcript.disk_row_count(),
        1,
        "a rewind of the newest turn does not stale the older-history read"
    );
}

/// A chained read continues the loaded disk-rows stack upward from where that
/// stack begins; its window is trusted without an overlap match because the
/// stack's own seam was matched when it loaded. Returning to the tail releases
/// the stack, so the basis of that trust is gone: the stale result must not
/// apply. Applying it would prepend rows cut against a seam the view no
/// longer holds — the fresh scroll-back has to re-dispatch a tail read that
/// re-matches the overlap against the current front row.
#[test]
fn test_tail_return_stales_chain() {
    let mut app = working_app(30);
    let front = app.sessions.current.transcript.frame_window_start();
    app.sessions.current.transcript.prepend_disk_rows(
        NamedRows::from_lines(vec![TranscriptLine::User("loaded older".into())]),
        4096,
        front,
    );
    assert_eq!(
        app.sessions.current.transcript.disk_front(),
        DiskFront::At(4096)
    );
    let tx = inject_read(&mut app);

    // The reader returns to the tail: the loaded stack is released.
    app.scroll_transcript_follow_tail();
    app.rebuild_transcript();
    assert_eq!(
        app.sessions.current.transcript.disk_front(),
        DiskFront::Unloaded,
        "the tail return released the loaded stack"
    );

    // The reader scrolls back up while the stale chain read is still on file,
    // and the result lands.
    app.park_scroll_at(0);
    tx.send(landed_rows("chained older", 100)).ok();
    app.pump_history_read();

    assert_eq!(
        app.sessions.current.transcript.disk_row_count(),
        0,
        "a chain read whose loaded stack was released does not apply"
    );
}

/// A worker that died or dropped its sender without sending must not leave its
/// record on file: the pump would keep looking at a read that can never land,
/// and nothing would latch the front. Dropping the lease is what such a worker
/// looks like from the owner's side, so the two counts come apart the way they
/// do in production — the budget already says the walk is over, and the record
/// is what is left to clear. The pump sees Disconnected rather than Pending,
/// clears it, and latches the front to Stopped so a dead worker cannot drive a
/// re-dispatch storm.
#[test]
fn test_disconnect_clears_record() {
    let mut app = working_app(0);
    assert_ne!(
        app.sessions.current.transcript.disk_front(),
        DiskFront::Stopped,
        "the front is open before a dead worker latches it"
    );
    let (tx, rx) = mpsc::channel::<HistoryReadOutcome>();
    drop(tx);
    let front = app.sessions.current.transcript.frame_window_start();
    let disk_front = app.sessions.current.transcript.disk_front();
    drop(
        app.sessions
            .current
            .history_reads
            .dispatch(HistoryFingerprint::new(front, disk_front, None), rx),
    );
    assert!(
        app.sessions.current.history_reads.holds_pending(),
        "the record the dead worker left is still on file"
    );
    assert_eq!(
        app.sessions.current.history_reads.running(),
        0,
        "the lease going away freed the slot with it"
    );

    let landed = app.pump_history_read();

    assert!(!landed, "a disconnected worker sets no dirty flag");
    assert!(
        !app.sessions.current.history_reads.holds_pending(),
        "the record cleared, so the pump stops looking at a read that cannot land"
    );
    assert_eq!(
        app.sessions.current.transcript.disk_front(),
        DiskFront::Stopped,
        "the front latched to stop a re-dispatch storm"
    );
}

/// A read walked the frames a scroll-back opened toward. Returning to the tail
/// then scrolling off it again leaves the resident front unchanged but cancels
/// the running read, so a stale tail read arriving now belongs to a walk the
/// view no longer wants. It must not land: applying it would prepend its rows
/// over the gap between the two fronts, leaving a silent hole in the history.
#[test]
fn test_release_drops_stale_read() {
    // Enough frames that the rebuild cap leaves a non-zero capped front, so the
    // window reset actually advances the visible start.
    let mut app = working_app(600);
    let front = app.sessions.current.transcript.frame_window_start();
    drop(render_text(&app, 80, 24));
    // Scroll to the top: the loaded window opens below the capped front.
    app.park_scroll_at(0);
    app.sessions.current.loaded_from_frame.set(0);
    assert_eq!(
        app.visible_frame_start(),
        0,
        "the loaded window reaches the resident front"
    );
    // A tail read dispatches against the resident front while the window is
    // open, holding the sender so the test lands it later.
    let (tx, rx) = mpsc::channel::<HistoryReadOutcome>();
    let disk_front = app.sessions.current.transcript.disk_front();
    drop(
        app.sessions
            .current
            .history_reads
            .dispatch(HistoryFingerprint::new(front, disk_front, None), rx),
    );

    // Return to the tail: the boundary releases and the running read is
    // invalidated, so its generation no longer matches.
    app.scroll_transcript_follow_tail();
    let released_start = app.visible_frame_start();
    assert!(
        released_start > 0,
        "the release advanced the visible front past the loaded window"
    );

    // Scroll off the tail again before the stale read lands.
    app.scroll_transcript_line_up(3);
    tx.send(landed_rows("stale older", 100)).ok();
    app.pump_history_read();

    assert_eq!(
        app.sessions.current.transcript.disk_row_count(),
        0,
        "a tail read dispatched before the release does not apply after it"
    );
    assert!(
        app.sessions
            .current
            .transcript
            .iter()
            .all(|line| line.render() != "stale older"),
        "the stale row never enters the view, so no gap opens in the history"
    );
}
