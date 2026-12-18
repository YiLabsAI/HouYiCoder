//! Buffer-level checks for the typed row roles and their emphasis tiers.
//! Each test draws a small transcript through the real render path and reads
//! the painted cell styles back, so the visual weight a reader sees is pinned
//! where it lands.

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

use super::*;
use crate::app::handle_mouse;
use crate::transcript::rows::NamedRows;
use crate::view::ERROR_RED;

fn bash_call_named(command: &str, call_id: &str) -> TranscriptLine {
    TranscriptLine::Tool {
        name: "bash".into(),
        tool: "bash".into(),
        status: tool_call_brief("bash", &serde_json::json!({ "command": command })),
        invocation: command.into(),
        outcome: ToolOutcome::Success,
        call_id: call_id.into(),
        background_task: None,
        body: String::new(),
        is_diff: false,
    }
}

fn result_with(
    call_id: &str,
    body: &str,
    outcome: ToolOutcome,
    background_task: Option<BackgroundTaskId>,
) -> TranscriptLine {
    TranscriptLine::Tool {
        name: "result".into(),
        tool: "bash".into(),
        status: String::new(),
        invocation: String::new(),
        outcome,
        call_id: call_id.into(),
        background_task,
        body: body.into(),
        is_diff: false,
    }
}

fn buffer_rows(buf: &Buffer) -> Vec<String> {
    let area = buf.area();
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                .collect()
        })
        .collect()
}

/// The cell where a needle starts, found by walking cell symbols so a wide
/// glyph ahead of it does not shift the column.
fn locate(buf: &Buffer, needle: &str) -> (u16, u16) {
    let area = buf.area();
    for y in 0..area.height {
        let row: String = (0..area.width)
            .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
            .collect();
        let Some(byte) = row.find(needle) else {
            continue;
        };
        let target = row[..byte].chars().count();
        let mut chars = 0usize;
        for x in 0..area.width {
            if chars == target {
                return (x, y);
            }
            chars += buf.cell((x, y)).map_or(" ", |c| c.symbol()).chars().count();
        }
    }
    panic!("no row holds {needle:?}:\n{}", buffer_rows(buf).join("\n"));
}

/// Ordinary tool output that opens with Added reads as plain body text:
/// primary foreground and no bold, unlike the edit summary count numbers.
#[test]
fn test_plain_output_not_bold() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![result_with(
        "c1",
        "Added 3 users",
        ToolOutcome::Success,
        None,
    )]
    .into();
    let buf = render_buffer(&app, 80, 24);
    let (x, y) = locate(&buf, "Added 3 users");
    for i in 0.."Added 3 users".len() as u16 {
        let cell = buf.cell((x + i, y)).expect("body cell");
        assert_eq!(
            cell.style().fg,
            Some(Color::Reset),
            "plain output keeps the primary foreground: {cell:?}"
        );
        assert!(
            !cell.style().add_modifier.contains(Modifier::BOLD),
            "plain output is not bold: {cell:?}"
        );
    }
}

/// One screen shows all three tiers: an agent reply stays primary, a
/// collapsed tool group takes the gray secondary weight with its count bold,
/// and the group preview and a system note take the dark-gray tertiary weight.
#[test]
fn test_emphasis_tiers_render() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![
        TranscriptLine::Agent("reply body marker".into()),
        bash_call_named("echo group-one", "g1"),
        result_with("g1", "one", ToolOutcome::Success, None),
        bash_call_named("echo group-two", "g2"),
        result_with("g2", "two", ToolOutcome::Success, None),
        TranscriptLine::System("note body marker".into()),
    ]
    .into();
    let mut group = compute_fold_groups(app.sessions.current.transcript.lines(), false)
        .into_iter()
        .find(|g| g.end > g.start)
        .expect("the two bash calls fold into one group");
    group.hint = Some("echo group-preview".into());
    *app.sessions.current.transcript.fold_groups_mut() = vec![group];

    let buf = render_buffer(&app, 80, 24);
    let (x, y) = locate(&buf, "reply body marker");
    let reply = buf.cell((x, y)).expect("reply cell").style().fg;
    assert!(
        matches!(reply, None | Some(Color::Reset)),
        "an agent reply keeps the primary foreground: {reply:?}"
    );

    let (x, y) = locate(&buf, "Ra");
    let summary = buf.cell((x, y)).expect("summary cell");
    assert_eq!(
        summary.style().fg,
        Some(Color::Gray),
        "a collapsed group summary is secondary"
    );
    let (x, y) = locate(&buf, "2");
    let count = buf.cell((x, y)).expect("count cell");
    assert_eq!(count.style().fg, Some(Color::Gray));
    assert!(
        count.style().add_modifier.contains(Modifier::BOLD),
        "the count in a summary is bold"
    );

    let (x, y) = locate(&buf, "echo group-preview");
    assert_eq!(
        buf.cell((x, y)).expect("preview cell").style().fg,
        Some(Color::DarkGray),
        "a fold preview is tertiary"
    );
    let (x, y) = locate(&buf, "note body marker");
    assert_eq!(
        buf.cell((x, y)).expect("note cell").style().fg,
        Some(Color::DarkGray),
        "a system note is tertiary"
    );
}

/// A background task that finished successfully drops to the gray secondary
/// weight on both its call and result rows, while one still running keeps the
/// primary foreground.
#[test]
fn test_completed_task_dims() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![
        bash_call_named("cargo build", "c1"),
        result_with("c1", "", ToolOutcome::Success, Some(BackgroundTaskId(1))),
        bash_call_named("cargo test", "c2"),
        result_with(
            "c2",
            "Running in background (task #2)",
            ToolOutcome::Success,
            Some(BackgroundTaskId(2)),
        ),
        bash_call_named("cargo fmt", "c3"),
        result_with(
            "c3",
            "Failed after 1s",
            ToolOutcome::Error,
            Some(BackgroundTaskId(3)),
        ),
    ]
    .into();
    let tasks = &mut app.sessions.current.capabilities.tasks;
    tasks.record(BackgroundTaskSnapshot {
        id: BackgroundTaskId(1),
        status: BackgroundTaskStatus::Finished,
        command: "cargo build".into(),
        elapsed_ms: 9_000,
        exit_code: Some(0),
    });
    tasks.record(BackgroundTaskSnapshot {
        id: BackgroundTaskId(2),
        status: BackgroundTaskStatus::Running,
        command: "cargo test".into(),
        elapsed_ms: 1_000,
        exit_code: None,
    });
    tasks.record(BackgroundTaskSnapshot {
        id: BackgroundTaskId(3),
        status: BackgroundTaskStatus::Failed,
        command: "cargo fmt".into(),
        elapsed_ms: 1_000,
        exit_code: Some(1),
    });
    let buf = render_buffer(&app, 80, 24);
    let (x, y) = locate(&buf, "cargo build");
    assert_eq!(
        buf.cell((x, y)).expect("call cell").style().fg,
        Some(Color::Gray),
        "a finished task call row is secondary"
    );
    let (x, y) = locate(&buf, "Succeeded in");
    assert_eq!(
        buf.cell((x, y)).expect("result cell").style().fg,
        Some(Color::Gray),
        "a finished task result row is secondary"
    );
    let (x, y) = locate(&buf, "Running in background");
    assert_eq!(
        buf.cell((x, y)).expect("running cell").style().fg,
        Some(Color::Reset),
        "a running task keeps the primary foreground"
    );
    let (x, y) = locate(&buf, "cargo fmt");
    assert_eq!(
        buf.cell((x, y)).expect("failed call cell").style().fg,
        Some(Color::Reset),
        "a failed task call row keeps the primary foreground"
    );
    let (x, y) = locate(&buf, "Failed after");
    assert_eq!(
        buf.cell((x, y)).expect("failed result cell").style().fg,
        Some(ERROR_RED),
        "a failed task result keeps the semantic error color"
    );
}

/// A memory notice whose summary wraps keeps the title weight on every
/// summary row, and a clean click on the second wrapped row opens the notice
/// instead of tripping a subagent toggle.
#[test]
fn test_wrapped_notice_toggles() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![TranscriptLine::System(
        "Memory saved by the agent: 2 changes \u{00b7} /memory\n  updated alpha \u{00b7} scope: project"
            .into(),
    )]
    .into();
    let buf = render_buffer(&app, 24, 24);
    let summary_rows: Vec<usize> = {
        let rows = app.ui.frame.layout.last_transcript_rows.borrow();
        rows.iter()
            .enumerate()
            .filter(|(_, (role, _))| *role == RowRole::NoticeTitle)
            .map(|(i, _)| i)
            .collect()
    };
    assert!(
        summary_rows.len() >= 2,
        "the narrow pane wraps the notice summary: {:?}",
        app.ui.frame.layout.last_transcript_rows.borrow()
    );
    let second = summary_rows[1];
    let rect = app.ui.frame.layout.transcript_rect.get();
    let click_y = rect.y + second as u16;
    let cell = buf.cell((1, click_y)).expect("summary continuation cell");
    assert_eq!(
        cell.style().fg,
        Some(Color::Gray),
        "a wrapped summary row keeps the secondary weight"
    );
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: click_y,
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
    let opened = render_buffer(&app, 24, 24);
    let opened_rows = buffer_rows(&opened);
    assert!(
        opened_rows.iter().any(|r| r.contains("updated alpha"))
            && opened_rows.iter().any(|r| r.contains("project")),
        "clicking the wrapped summary row opens the notice:\n{}",
        opened_rows.join("\n")
    );
    let detail_role = {
        let rows = app.ui.frame.layout.last_transcript_rows.borrow();
        rows.iter()
            .find(|(_, text)| text.contains("updated alpha"))
            .map(|(role, _)| *role)
    };
    assert_eq!(
        detail_role,
        Some(RowRole::System),
        "an expanded notice detail row carries the system role"
    );
    let (x, y) = locate(&opened, "updated alpha");
    assert_eq!(
        opened.cell((x, y)).expect("detail cell").style().bg,
        Some(Color::Indexed(238)),
        "an expanded notice detail row sits on the expanded band"
    );
    assert!(
        app.ui.transcript_view.expanded.subagents.is_empty(),
        "the notice click must not expand a bogus subagent"
    );
}

/// Search highlighting is painted on the buffer: the focused match gets the
/// yellow current-match background and the other match the cyan highlight.
#[test]
fn test_search_highlight_cells() {
    let mut app = working_app();
    app.ui
        .transcript_view
        .replace_corpus_rows(NamedRows::from_lines(vec![
            TranscriptLine::Agent("first needle here".into()),
            TranscriptLine::Agent("second needle there".into()),
        ]));
    app.ui
        .transcript_view
        .set_search_state_for_test(true, "needle", vec![0, 1], 0);
    let buf = render_buffer(&app, 80, 24);
    let rows = buffer_rows(&buf);
    let first_y = rows
        .iter()
        .position(|r| r.contains("first needle"))
        .expect("the focused match row renders") as u16;
    let second_y = rows
        .iter()
        .position(|r| r.contains("second needle"))
        .expect("the other match row renders") as u16;
    let needle_x = |y: u16| rows[usize::from(y)].find("needle").expect("needle on row") as u16;
    let current = buf
        .cell((needle_x(first_y), first_y))
        .expect("current cell");
    assert_eq!(current.style().bg, Some(Color::Yellow));
    assert_eq!(current.style().fg, Some(Color::Black));
    assert!(current.style().add_modifier.contains(Modifier::BOLD));
    let other = buf
        .cell((needle_x(second_y), second_y))
        .expect("other cell");
    assert_eq!(other.style().fg, Some(Color::Cyan));
    assert!(other.style().add_modifier.contains(Modifier::BOLD));
    assert_ne!(other.style().bg, Some(Color::Yellow));
}
