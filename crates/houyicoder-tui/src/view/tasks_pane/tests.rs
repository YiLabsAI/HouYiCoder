//! The /tasks pane: what the list and the detail render, and the keys that
//! open, drill into, stop, and close them.

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crate::test_harness::key;
use crossterm::event::KeyCode;
use houyicoder_protocol::envelope::ClientFrame;
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::FrontendRequest;
use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskDetail, BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};

use crate::composition;
use crate::keys::handle_working;
use crate::state::{App, Pane, Screen};
use crate::test_harness::{TransportEvent, live_session, render_text, wait_for_request};

use super::rows::TaskRow;
use super::{body_lines, header_line, status_word, task_lines};

fn snapshot(
    id: u64,
    status: BackgroundTaskStatus,
    command: &str,
    elapsed_ms: u64,
    exit_code: Option<i32>,
) -> BackgroundTaskSnapshot {
    BackgroundTaskSnapshot {
        id: BackgroundTaskId(id),
        status,
        command: command.into(),
        elapsed_ms,
        exit_code,
    }
}

/// The pane open on a list of one running and one finished task.
fn tasks_app() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Tasks;
    app.sessions.current.capabilities.tasks.replace_all(vec![
        snapshot(1, BackgroundTaskStatus::Running, "cargo build", 4_000, None),
        snapshot(
            2,
            BackgroundTaskStatus::Finished,
            "npm test",
            72_400,
            Some(0),
        ),
    ]);
    app
}

fn detail(id: u64, status: BackgroundTaskStatus) -> BackgroundTaskDetail {
    BackgroundTaskDetail {
        id: BackgroundTaskId(id),
        status,
        command: "cargo build".into(),
        elapsed_ms: 5_000,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        tail: Vec::new(),
    }
}

/// Open one task's detail and fill it with a record, as a reply would.
fn open_detail(app: &mut App, record: BackgroundTaskDetail) {
    app.ui
        .panes
        .tasks_pane
        .open_detail(record.id, RequestId(1), Instant::now());
    assert!(app.ui.panes.tasks_pane.apply_detail(RequestId(1), record));
}

/// Every task gets a row carrying its number, state, run time, and command;
/// the title says how many still run and how many ended, and each section
/// carries its own count.
#[test]
fn test_list_rows_render() {
    let app = tasks_app();
    let out = render_text(&app, 80, 24);
    assert!(out.contains("1 running \u{00b7} 1 completed"), "{out}");
    assert!(
        out.contains("Running (1)") && out.contains("Completed (1)"),
        "{out}"
    );
    assert!(out.contains("#1") && out.contains("#2"), "{out}");
    assert!(
        out.contains("background") && out.contains("succeeded"),
        "{out}"
    );
    assert!(out.contains("4s"), "{out}");
    assert!(out.contains("1m 12s"), "{out}");
    assert!(
        out.contains("cargo build") && out.contains("npm test"),
        "each row names its command: {out}"
    );
    assert!(
        out.contains("Enter open") && out.contains("Esc close"),
        "{out}"
    );
}

/// The pane open on a session holding exactly these tasks.
fn app_with(tasks: Vec<BackgroundTaskSnapshot>) -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Tasks;
    app.sessions.current.capabilities.tasks.replace_all(tasks);
    app
}

/// Running commands come first, then ended ones, each group newest first, so
/// the work still in flight and the most recent work are both above the fold.
#[test]
fn test_list_groups_by_state() {
    let app = app_with(vec![
        snapshot(
            1,
            BackgroundTaskStatus::Finished,
            "old done",
            1_000,
            Some(0),
        ),
        snapshot(2, BackgroundTaskStatus::Running, "still up", 2_000, None),
        snapshot(
            3,
            BackgroundTaskStatus::Finished,
            "new done",
            3_000,
            Some(0),
        ),
        snapshot(4, BackgroundTaskStatus::Running, "fresh", 4_000, None),
    ]);
    let out = render_text(&app, 80, 24);
    let running_at = out.find("Running (2)").unwrap_or(usize::MAX);
    let fourth = out.find("#4").unwrap_or(usize::MAX);
    let second = out.find("#2").unwrap_or(usize::MAX);
    let ended_at = out.find("Completed (2)").unwrap_or(usize::MAX);
    let third = out.find("#3").unwrap_or(usize::MAX);
    let first = out.find("#1").unwrap_or(usize::MAX);
    assert!(
        running_at < fourth && fourth < second && second < ended_at,
        "the running section leads with its newest task: {out}"
    );
    assert!(
        ended_at < third && third < first,
        "the ended section leads with its newest task: {out}"
    );
}

/// The marker names a task, not a row: a newer task arriving above the
/// selection moves the rows but not the selection.
#[test]
fn test_marker_follows_selected_task() {
    let mut app = app_with(vec![
        snapshot(1, BackgroundTaskStatus::Running, "older", 1_000, None),
        snapshot(2, BackgroundTaskStatus::Running, "newer", 2_000, None),
    ]);
    handle_working(&mut app, key(KeyCode::Down));
    assert!(render_text(&app, 80, 24).contains("\u{25b6} #1"));
    app.sessions.current.capabilities.tasks.record(snapshot(
        3,
        BackgroundTaskStatus::Running,
        "newest",
        3_000,
        None,
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("\u{25b6} #1"),
        "the selection stays on task #1: {out}"
    );
    assert!(
        !out.contains("\u{25b6} #2") && !out.contains("\u{25b6} #3"),
        "no other row borrows the marker: {out}"
    );
}

/// A task that ends moves to the ended section, and the selection goes with
/// it: k then refuses that task instead of stopping whichever task the row it
/// used to occupy now holds.
#[test]
fn test_kill_targets_selected_task() {
    let (mut app, events) = live_session();
    app.sessions.current.capabilities.tasks.replace_all(vec![
        snapshot(1, BackgroundTaskStatus::Running, "doomed", 1_000, None),
        snapshot(2, BackgroundTaskStatus::Running, "survivor", 2_000, None),
    ]);
    app.ui.navigation.pane = Pane::Tasks;
    handle_working(&mut app, key(KeyCode::Down));
    assert!(render_text(&app, 80, 24).contains("\u{25b6} #1"));
    app.sessions.current.capabilities.tasks.record(snapshot(
        1,
        BackgroundTaskStatus::Killed,
        "doomed",
        1_500,
        None,
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("\u{25b6} #1") && out.contains("Completed (1)"),
        "the selection follows the task into the ended section: {out}"
    );
    handle_working(&mut app, key(KeyCode::Char('s')));
    assert!(
        !kill_request_sent(&events),
        "an ended task under the selection must not be stopped"
    );
    let out = render_text(&app, 80, 24);
    assert!(out.contains("#1: not running"), "{out}");
}

/// Opening the pane lands on its first row whatever the last visit left
/// selected: the newest running task, even when a newer task has ended.
#[test]
fn test_open_selects_first() {
    let (mut app, _events) = live_session();
    app.sessions.current.capabilities.tasks.replace_all(vec![
        snapshot(1, BackgroundTaskStatus::Running, "one", 1_000, None),
        snapshot(2, BackgroundTaskStatus::Finished, "two", 2_000, None),
        snapshot(3, BackgroundTaskStatus::Running, "three", 3_000, None),
    ]);
    app.ui.navigation.pane = Pane::Transcript;
    app.ui.input.editor.clear();
    handle_working(&mut app, key(KeyCode::Down));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("\u{25b6} #3"),
        "the pane opens on its first row, the newest running task: {out}"
    );
    handle_working(&mut app, key(KeyCode::Down));
    assert!(render_text(&app, 80, 24).contains("\u{25b6} #1"));
    handle_working(&mut app, key(KeyCode::Down));
    assert!(render_text(&app, 80, 24).contains("\u{25b6} #2"));
    handle_working(&mut app, key(KeyCode::Esc));
    handle_working(&mut app, key(KeyCode::Down));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("\u{25b6} #3"),
        "reopening returns to the first row: {out}"
    );
}

/// The cursor marker sits on the selected row and moves with Down.
#[test]
fn test_list_marker_follows_cursor() {
    let mut app = tasks_app();
    let first = render_text(&app, 80, 24);
    assert!(first.contains("\u{25b6} #1"), "{first}");
    assert!(!first.contains("\u{25b6} #2"), "{first}");
    handle_working(&mut app, key(KeyCode::Down));
    let second = render_text(&app, 80, 24);
    assert!(second.contains("\u{25b6} #2"), "{second}");
    assert!(!second.contains("\u{25b6} #1"), "{second}");
}

/// A session that moved nothing to the background says so rather than
/// showing a blank pane with no explanation, and draws no section heading for
/// a group that does not exist.
#[test]
fn test_empty_list_explains() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Tasks;
    let out = render_text(&app, 80, 24);
    assert!(out.contains("No background commands."), "{out}");
    assert!(
        !out.contains("Running (") && !out.contains("Completed ("),
        "an empty list has no sections: {out}"
    );
    assert!(
        !out.contains("s stop") && !out.contains("Enter open"),
        "an empty list offers neither action: {out}"
    );
}

/// The kill hint belongs to the selected row: moving onto an ended task drops
/// it, because that row has nothing left to stop.
#[test]
fn test_kill_hint_tracks_selection() {
    let mut app = tasks_app();
    let first = render_text(&app, 80, 24);
    assert!(first.contains("s stop"), "{first}");
    handle_working(&mut app, key(KeyCode::Down));
    let second = render_text(&app, 80, 24);
    assert!(!second.contains("s stop"), "{second}");
    assert!(second.contains("Enter open"), "{second}");
}

/// A run measured below a second states its milliseconds rather than rounding
/// to a zero it never took.
#[test]
fn test_row_reports_milliseconds() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Tasks;
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Finished,
            "true",
            420,
            Some(0),
        )]);
    let out = render_text(&app, 80, 24);
    assert!(out.contains("420ms"), "{out}");
    let mut record = detail(1, BackgroundTaskStatus::Finished);
    record.elapsed_ms = 420;
    open_detail(&mut app, record);
    let out = render_text(&app, 80, 24);
    assert!(out.contains("420ms"), "{out}");
    app.ui.panes.tasks_pane.close_detail();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Killed,
            "true",
            0,
            None,
        )]);
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("<1ms"),
        "a zero span reads as under a millisecond: {out}"
    );
}

/// An ended task's detail shows the output the command produced, with
/// standard error under its own label. The header carries identity and state;
/// the command sits in the scrollable body.
#[test]
fn test_detail_shows_output() {
    let mut app = tasks_app();
    let mut record = detail(2, BackgroundTaskStatus::Finished);
    record.stdout = "Compiling houyicoder-tui\nFinished dev profile".into();
    record.stderr = "warning: unused variable".into();
    open_detail(&mut app, record);
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("#2  succeeded \u{00b7} 5s"),
        "the header names the task and its state: {out}"
    );
    assert!(
        out.contains("command") && out.contains("cargo build"),
        "the body carries the whole command: {out}"
    );
    assert!(out.contains("Compiling houyicoder-tui"), "{out}");
    assert!(out.contains("Finished dev profile"), "{out}");
    assert!(
        out.contains("stdout") && out.contains("stderr"),
        "two streams each carry a label so they stay distinguishable: {out}"
    );
    assert!(out.contains("warning: unused variable"), "{out}");
    assert!(
        !out.contains("s stop"),
        "an ended task shows no stop hint: {out}"
    );
    assert!(out.contains("Esc back"), "{out}");
}

/// An ended task shows how it ended, its run time, and its exit status, and
/// drops the kill hint because there is nothing left to stop.
#[test]
fn test_detail_reports_ending() {
    let mut app = tasks_app();
    let mut record = detail(2, BackgroundTaskStatus::Finished);
    record.elapsed_ms = 72_400;
    record.exit_code = Some(0);
    record.stdout = "all tests passed".into();
    open_detail(&mut app, record);
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("succeeded \u{00b7} 1m 12s \u{00b7} exit 0"),
        "{out}"
    );
    assert!(out.contains("all tests passed"), "{out}");
    assert!(!out.contains("s stop"), "nothing left to stop: {out}");
}

/// A waiting task's detail offers the move and the stop; a task running on
/// its own offers only the stop.
#[test]
fn test_detail_offers_move_waiting() {
    let mut app = tasks_app();
    open_detail(&mut app, detail(2, BackgroundTaskStatus::Foreground));
    let waiting = render_text(&app, 80, 24);
    assert!(waiting.contains("b background"), "{waiting}");
    assert!(waiting.contains("s stop"), "{waiting}");

    let mut app = tasks_app();
    open_detail(&mut app, detail(2, BackgroundTaskStatus::Running));
    let running = render_text(&app, 80, 24);
    assert!(
        !running.contains("b background"),
        "a running task has nothing to move: {running}"
    );
}

/// A lone standard output stream still carries its label, so it announces
/// itself on the same terms as the other output sections.
#[test]
fn test_detail_labels_stdout() {
    let mut app = tasks_app();
    let mut record = detail(2, BackgroundTaskStatus::Finished);
    record.stdout = "Compiling houyicoder-tui\nFinished dev profile".into();
    open_detail(&mut app, record);
    let out = render_text(&app, 80, 24);
    let label_at = out.find("stdout").expect("stdout label");
    let text_at = out.find("Compiling houyicoder-tui").expect("output text");
    assert!(
        label_at < text_at,
        "the label sits above its own lines: {out}"
    );
}

/// A task that has not printed through the captured streams yet shows the
/// live tail instead of an empty body.
#[test]
fn test_detail_shows_tail() {
    let mut app = tasks_app();
    let mut record = detail(1, BackgroundTaskStatus::Running);
    record.tail = vec!["building 12 of 40".into()];
    open_detail(&mut app, record);
    let out = render_text(&app, 80, 24);
    assert!(out.contains("building 12 of 40"), "{out}");
}

/// Terminal control sequences a command prints are markup for a terminal,
/// not cells: a title-set escape in the command, in the output, or in the
/// live tail must reach the pane as the text around it, never as the bytes
/// themselves. The pane's own rows are read here because the cell buffer
/// already drops control characters, which would hide a row that never
/// stripped them.
#[test]
fn test_pane_strips_escape_codes() {
    let task = snapshot(
        1,
        BackgroundTaskStatus::Running,
        "\u{1b}]0;owned\u{7}cargo build",
        4_000,
        None,
    );
    let (rows, _) = task_lines(&[TaskRow::Running(&task)], 0, 80);
    let list: String = rows[1]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(
        !list.contains('\u{1b}'),
        "the row shows no escape: {list:?}"
    );
    assert!(list.contains("cargo build"), "{list}");

    let mut record = detail(1, BackgroundTaskStatus::Running);
    record.command = "\u{1b}]0;owned\u{7}cargo build".into();
    record.stdout = "\u{1b}[31mwarning: red\u{1b}[0m".into();
    record.stderr = "\u{1b}[33merror: yellow\u{1b}[0m".into();
    record.tail = vec!["\u{1b}[36mtail text\u{1b}[0m".into()];
    let head: String = header_line(BackgroundTaskId(1), Some(&record))
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(!head.contains('\u{1b}'), "the header shows no escape");
    let body: String = body_lines(Some(&record))
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !body.contains('\u{1b}'),
        "the output shows no escape: {body:?}"
    );
    assert!(
        body.contains("cargo build"),
        "the command reaches the body: {body}"
    );
    assert!(body.contains("warning: red"), "{body}");
    assert!(body.contains("error: yellow"), "{body}");

    let mut held = detail(1, BackgroundTaskStatus::Running);
    held.tail = record.tail.clone();
    let tail: String = body_lines(Some(&held))
        .iter()
        .flat_map(|line| line.spans.iter())
        .map(|span| span.content.as_ref())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !tail.contains('\u{1b}'),
        "the tail shows no escape: {tail:?}"
    );
    assert!(tail.contains("tail text"), "{tail}");
}

/// Scrolling the detail moves the visible window: the first lines leave the
/// screen as later output arrives, and the state row above stays put.
#[test]
fn test_detail_scrolls_output() {
    let mut app = tasks_app();
    let mut record = detail(2, BackgroundTaskStatus::Finished);
    record.stdout = (1..=60)
        .map(|n| format!("line {n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    open_detail(&mut app, record);
    let first = render_text(&app, 80, 24);
    assert!(first.contains("line 01"), "{first}");
    assert!(!first.contains("line 60"), "{first}");
    for _ in 0..6 {
        handle_working(&mut app, key(KeyCode::PageDown));
    }
    let later = render_text(&app, 80, 24);
    assert!(later.contains("line 60"), "{later}");
    assert!(!later.contains("line 01"), "{later}");
    assert!(
        later.contains("succeeded \u{00b7} 5s"),
        "the state row stays fixed: {later}"
    );
}

/// Down on an empty input opens the pane and asks the host for the list.
#[test]
fn test_down_opens_tasks_pane() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Running,
            "cargo build",
            4_000,
            None,
        )]);
    app.ui.input.editor.clear();
    app.ui.navigation.pane = Pane::Transcript;
    handle_working(&mut app, key(KeyCode::Down));
    assert_eq!(app.ui.navigation.pane, Pane::Tasks);
    wait_for_request(&events, |req| {
        matches!(req, FrontendRequest::ListBackgroundTasks)
    });
}

/// Esc in the detail returns to the list, and Esc there closes the pane: one
/// level per press, never both.
#[test]
fn test_esc_returns_to_list() {
    let mut app = tasks_app();
    open_detail(&mut app, detail(2, BackgroundTaskStatus::Finished));
    handle_working(&mut app, key(KeyCode::Esc));
    assert_eq!(app.ui.navigation.pane, Pane::Tasks, "the list stays open");
    assert!(
        app.ui.panes.tasks_pane.detail().is_none(),
        "the detail closed"
    );
    handle_working(&mut app, key(KeyCode::Esc));
    assert_eq!(app.ui.navigation.pane, Pane::Transcript);
}

/// Enter on a row opens that task's detail and asks the host for its record.
#[test]
fn test_enter_opens_task_detail() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Running,
            "cargo build",
            4_000,
            None,
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    handle_working(&mut app, key(KeyCode::Enter));
    assert_eq!(
        app.ui.panes.tasks_pane.detail().map(|detail| detail.id()),
        Some(BackgroundTaskId(1))
    );
    wait_for_request(&events, |req| {
        matches!(
            req,
            FrontendRequest::BackgroundTaskDetail { id } if *id == BackgroundTaskId(1)
        )
    });
}

/// s stops the running task under the cursor by asking the host to kill it.
#[test]
fn test_kill_stops_running_task() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Running,
            "cargo build",
            4_000,
            None,
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    handle_working(&mut app, key(KeyCode::Char('s')));
    wait_for_request(&events, |req| {
        matches!(
            req,
            FrontendRequest::KillBackgroundTask { id } if *id == BackgroundTaskId(1)
        )
    });
}

/// A finished task has nothing to stop: s sends no request and tells the user
/// why it did nothing.
#[test]
fn test_kill_skips_finished_task() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Finished,
            "npm test",
            9_000,
            Some(0),
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    handle_working(&mut app, key(KeyCode::Char('s')));
    assert!(
        !kill_request_sent(&events),
        "an ended task must not be stopped"
    );
    let out = render_text(&app, 80, 24);
    assert!(out.contains("#1: not running"), "{out}");
}

/// The detail offers the stop key on a running task, and s sends the stop
/// from there without leaving the detail.
#[test]
fn test_stop_from_detail() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Running,
            "cargo build",
            4_000,
            None,
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    open_detail(&mut app, detail(1, BackgroundTaskStatus::Running));
    handle_working(&mut app, key(KeyCode::Char('s')));
    wait_for_request(&events, |req| {
        matches!(
            req,
            FrontendRequest::KillBackgroundTask { id } if *id == BackgroundTaskId(1)
        )
    });
    assert!(
        app.ui.panes.tasks_pane.detail().is_some(),
        "s stays in the detail"
    );
}

/// The row words name placement and finish outcome rather than internal
/// lifecycle names.
#[test]
fn test_status_words() {
    assert_eq!(status_word(&BackgroundTaskStatus::Foreground), "foreground");
    assert_eq!(status_word(&BackgroundTaskStatus::Running), "background");
    assert_eq!(status_word(&BackgroundTaskStatus::Finished), "succeeded");
    assert_eq!(status_word(&BackgroundTaskStatus::Failed), "failed");
    assert_eq!(status_word(&BackgroundTaskStatus::Killed), "stopped");
    assert_eq!(status_word(&BackgroundTaskStatus::TimedOut), "timed out");
    assert_eq!(
        status_word(&BackgroundTaskStatus::Unknown("queued".into())),
        "queued"
    );
}

/// Whether a kill request reached the transport within the wait window.
fn kill_request_sent(events: &Receiver<TransportEvent>) -> bool {
    let mut sent = false;
    while let Ok(TransportEvent::Frame(frame)) = events.recv_timeout(Duration::from_millis(100)) {
        if let Ok(ClientFrame::Request(request)) = serde_json::from_str(&frame)
            && matches!(request.payload, FrontendRequest::KillBackgroundTask { .. })
        {
            sent = true;
        }
    }
    sent
}

/// A command wider than the pane and longer than the old 200-char cap is
/// shown whole in the detail: the body wraps it rather than eliding it, so
/// both the leading and trailing words of the command are visible and no
/// truncation ellipsis appears.
#[test]
fn test_detail_wraps_long_command() {
    let mut app = tasks_app();
    let mut record = detail(1, BackgroundTaskStatus::Running);
    let head = "cd /workspace/project/hicoder";
    let tail = "grep -iE 'total|passed|failed' run.log";
    let filler = " && step-".repeat(30);
    record.command = format!("{head}{filler}{tail}");
    assert!(
        record.command.chars().count() > 200,
        "the command must exceed the old cap to prove the fix"
    );
    assert!(record.command.chars().count() > 80, "and the pane width");
    open_detail(&mut app, record);
    let out = render_text(&app, 80, 40);
    assert!(out.contains(head), "the command's head is visible: {out}");
    assert!(
        out.contains(tail),
        "the command's tail is visible once wrapped: {out}"
    );
    assert!(
        !out.contains('\u{2026}'),
        "the detail never elides the command: {out}"
    );
}

/// A multi-line command keeps every line in the detail, each on its own row,
/// separated from the output that follows.
#[test]
fn test_detail_shows_multiline() {
    let mut app = tasks_app();
    let mut record = detail(2, BackgroundTaskStatus::Finished);
    record.command =
        "cd /work/repo\nexport FOO=1\nmake check > $TMPDIR/mc.log 2>&1\necho done".into();
    record.stdout = "all green".into();
    open_detail(&mut app, record);
    let out = render_text(&app, 80, 40);
    for line in ["cd /work/repo", "export FOO=1", "make check", "echo done"] {
        assert!(out.contains(line), "line {line:?} survives: {out}");
    }
    let command_at = out.find("echo done").unwrap_or(usize::MAX);
    let output_at = out.find("all green").unwrap_or(usize::MAX);
    assert!(
        command_at < output_at,
        "the command sits above the output: {out}"
    );
}

/// Scrolling a detail with a long command and long output keeps the header
/// fixed: the number and state stay on screen after PageDown, and scrolling
/// back to the top shows the command's first line again.
#[test]
fn test_detail_scroll_keeps_header() {
    let mut app = tasks_app();
    let mut record = detail(1, BackgroundTaskStatus::Running);
    record.command = "head-of-command\n".to_string() + &"arg\n".repeat(20);
    record.stdout = (1..=80)
        .map(|n| format!("out {n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    open_detail(&mut app, record);
    let first = render_text(&app, 80, 24);
    assert!(first.contains("head-of-command"), "{first}");
    for _ in 0..8 {
        handle_working(&mut app, key(KeyCode::PageDown));
    }
    let scrolled = render_text(&app, 80, 24);
    assert!(
        scrolled.contains("#1  background"),
        "the fixed header keeps the number and state: {scrolled}"
    );
    assert!(
        !scrolled.contains("head-of-command"),
        "the command scrolled out of view: {scrolled}"
    );
    for _ in 0..8 {
        handle_working(&mut app, key(KeyCode::PageUp));
    }
    let back = render_text(&app, 80, 24);
    assert!(
        back.contains("head-of-command"),
        "scrolling back shows the command again: {back}"
    );
}

/// b asks the host to move the waiting task to the background, naming the
/// row the pane shows.
#[test]
fn test_detach_sends_request() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Foreground,
            "cargo build",
            4_000,
            None,
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    handle_working(&mut app, key(KeyCode::Char('b')));
    wait_for_request(&events, |req| {
        matches!(
            req,
            FrontendRequest::DetachBackgroundTask { id } if *id == BackgroundTaskId(1)
        )
    });
}

/// A task already running on its own has nothing to move: b sends no
/// request and tells the user why.
#[test]
fn test_detach_skips_running() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Running,
            "cargo build",
            4_000,
            None,
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    handle_working(&mut app, key(KeyCode::Char('b')));
    assert!(
        !detach_request_sent(&events),
        "a running task must not be moved again"
    );
    let out = render_text(&app, 80, 24);
    assert!(out.contains("#1: already in the background"), "{out}");
}

/// A completed task cannot move again: b sends no request and says the task
/// already completed rather than calling it background work.
#[test]
fn test_detach_skips_completed() {
    let (mut app, events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Finished,
            "cargo build",
            4_000,
            Some(0),
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    handle_working(&mut app, key(KeyCode::Char('b')));
    assert!(
        !detach_request_sent(&events),
        "a completed task must not be moved"
    );
    let out = render_text(&app, 80, 24);
    assert!(out.contains("#1: already completed"), "{out}");
}

/// Whether a detach request reached the transport within the wait window.
fn detach_request_sent(events: &Receiver<TransportEvent>) -> bool {
    let mut sent = false;
    while let Ok(TransportEvent::Frame(frame)) = events.recv_timeout(Duration::from_millis(100)) {
        if let Ok(ClientFrame::Request(request)) = serde_json::from_str(&frame)
            && matches!(
                request.payload,
                FrontendRequest::DetachBackgroundTask { .. }
            )
        {
            sent = true;
        }
    }
    sent
}

/// The footer offers the move only on a row whose call still waits.
#[test]
fn test_move_hint_only_foreground() {
    let (mut app, _events) = live_session();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Foreground,
            "cargo build",
            4_000,
            None,
        )]);
    app.ui.navigation.pane = Pane::Tasks;
    let waiting = render_text(&app, 80, 24);
    assert!(
        waiting.contains("b background"),
        "a waiting row offers the move: {waiting}"
    );
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![snapshot(
            1,
            BackgroundTaskStatus::Running,
            "cargo build",
            4_000,
            None,
        )]);
    let running = render_text(&app, 80, 24);
    assert!(
        !running.contains("b background"),
        "a running row has nothing to move: {running}"
    );
}

/// A waiting row leaves the list the moment its call ends, and the host
/// pushes no event for it. The next list is where the pane learns the row is
/// gone: the detail closes back to the list and the read it was waiting on is
/// not reported as an error.
#[test]
fn test_vanished_row_closes_detail() {
    let mut app = tasks_app();
    open_detail(&mut app, detail(2, BackgroundTaskStatus::Foreground));
    app.ui
        .panes
        .tasks_pane
        .mark_detail_read(RequestId(2), Instant::now());
    app.apply_background_tasks(Vec::new());
    assert!(
        app.ui.panes.tasks_pane.detail().is_none(),
        "the row is gone"
    );
    assert!(
        app.ui.panes.tasks_pane.fail_read(RequestId(2)),
        "the error is stale"
    );
    let out = render_text(&app, 80, 24);
    assert!(out.contains("No background commands."), "{out}");
}
