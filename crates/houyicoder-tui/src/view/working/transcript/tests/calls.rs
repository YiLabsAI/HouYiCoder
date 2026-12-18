//! Standalone tool-call expansion and system notice wrapping at the row
//! layer: a truncated call opens by click or Ctrl+O, and the count path
//! agrees with the rows the render emits in both states.

use super::super::call_expand_id;
use super::*;
use crate::app::handle_mouse;
use crate::brief::tool_call_brief;
use crate::keys::handle_ctrl_o;
use crate::state::App;
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

fn failed_bash(command: &str) -> Vec<TranscriptLine> {
    vec![
        TranscriptLine::Tool {
            name: "bash".into(),
            tool: "bash".into(),
            status: tool_call_brief("bash", &serde_json::json!({ "command": command })),
            invocation: command.into(),
            outcome: ToolOutcome::Error,
            call_id: "c1".into(),
            background_task: None,
            body: String::new(),
            is_diff: false,
        },
        TranscriptLine::Tool {
            name: "result".into(),
            tool: "result".into(),
            status: String::new(),
            invocation: String::new(),
            outcome: ToolOutcome::Error,
            call_id: "c1".into(),
            background_task: None,
            body: "boom".into(),
            is_diff: false,
        },
    ]
}

fn call_app() -> (App, String) {
    let mut app = working_app();
    let command = format!("echo start-{}-TAILMARK", "x".repeat(140));
    app.sessions.current.transcript = failed_bash(&command).into();
    (app, command)
}

fn click_call_row(app: &mut App) {
    let target = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("Bash("))
        .expect("the call row is on screen");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y + target as u16,
        modifiers: KeyModifiers::NONE,
    };
    handle_mouse(app, down);
    handle_mouse(
        app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..down
        },
    );
}

/// A long Bash call whose result is one line expands through Ctrl+O and
/// collapses again, and the count path matches the emitted rows throughout.
#[test]
fn test_long_call_expands() {
    let (mut app, _) = call_app();
    let folded = render_text(&app, 48, 24);
    assert!(
        !folded.contains("TAILMARK"),
        "the call is cut at this width:\n{folded}"
    );
    assert!(
        folded.contains(detect_glyph_set().ellipsis()),
        "the cut is marked:\n{folded}"
    );
    assert_eq!(
        app.fold_aware_rows(None),
        app.whole_scroll().total.get(),
        "count matches render before expanding"
    );
    handle_ctrl_o(&mut app);
    let opened = render_text(&app, 48, 24);
    assert!(
        opened.contains("TAILMARK"),
        "Ctrl+O shows the full command:\n{opened}"
    );
    assert_eq!(
        app.fold_aware_rows(None),
        app.whole_scroll().total.get(),
        "count matches render after expanding"
    );
    handle_ctrl_o(&mut app);
    let closed = render_text(&app, 48, 24);
    assert!(
        !closed.contains("TAILMARK"),
        "the same chord folds the call back:\n{closed}"
    );
}

/// A clean click on the truncated call row toggles the same expansion the
/// chord reaches.
#[test]
fn test_long_call_click_expands() {
    let (mut app, _) = call_app();
    drop(render_text(&app, 48, 24));
    click_call_row(&mut app);
    assert!(
        app.ui.transcript_view.expanded.results.contains("c1"),
        "the click publishes the call id on the row and toggles it"
    );
    let opened = render_text(&app, 48, 24);
    assert!(
        opened.contains("TAILMARK"),
        "the clicked call shows its full command:\n{opened}"
    );
    assert_eq!(
        app.fold_aware_rows(None),
        app.whole_scroll().total.get(),
        "count matches render after the click"
    );
}

/// A system notice wraps under the marker with continuation rows hanging at
/// the marker width, and the count path emits the same row count.
#[test]
fn test_notice_hangs_indent() {
    let mut app = working_app();
    let notice = format!("a long notice {} TAIL", "x".repeat(80));
    let line = TranscriptLine::System(notice);
    app.sessions.current.transcript = vec![line.clone()].into();
    let out = render_text(&app, 40, 20);
    assert!(out.contains("TAIL"), "the notice renders:\n{out}");
    let width = app.ui.frame.feedback.transcript_width.get();
    let mut sink = RowSet::default();
    assert!(push_line_rows(&line, None, None, width, &app, &mut sink));
    let rows: Vec<String> = sink.rows().iter().map(|row| row.1.clone()).collect();
    assert!(rows.len() > 1, "the notice wraps: {rows:?}");
    let marker = detect_glyph_set().notice_marker();
    assert!(
        rows[0].starts_with(&format!("{marker} ")),
        "the marker leads the first row: {rows:?}"
    );
    for row in &rows[1..] {
        assert!(
            row.starts_with("  "),
            "continuation rows hang two columns: {rows:?}"
        );
        assert!(
            !row.trim_start().starts_with(marker),
            "the marker is not repeated: {rows:?}"
        );
    }
    assert_eq!(
        app.line_display_rows(&line),
        rows.len(),
        "the count path matches the wrapped rows"
    );
}

/// The focused-expand fallback reaches the last result row or the last
/// standalone truncated call when no cursor anchors the row, and a line that
/// is not a call publishes no expand id.
#[test]
fn test_focused_toggle_fallback() {
    let (mut app, _) = call_app();
    drop(render_text(&app, 48, 24));
    app.toggle_focused_result_expand();
    assert!(
        app.ui.transcript_view.expanded.results.contains("c1"),
        "the result row in the fallback scan is toggled"
    );

    let mut only_call = working_app();
    only_call.sessions.current.transcript = failed_bash("echo a very long command")
        .into_iter()
        .take(1)
        .collect::<Vec<_>>()
        .into();
    drop(render_text(&only_call, 20, 12));
    only_call.toggle_focused_result_expand();
    assert!(
        only_call.ui.transcript_view.expanded.results.contains("c1"),
        "the truncated call row in the fallback scan is toggled"
    );

    assert!(
        call_expand_id(
            &TranscriptLine::System("note".into()),
            None,
            40,
            &app,
            false
        )
        .is_none(),
        "a non-call line publishes no expand id"
    );
}
