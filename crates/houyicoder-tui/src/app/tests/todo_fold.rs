//! Checklist fold gestures seen through the mouse and the key entry point:
//! which rows answer the fold, and what a list that hides nothing does with
//! the same gesture.

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::app::handle_mouse;
use crate::test_harness::{render_text, working_app};
use crate::todo_view::{TodoStatus, TodoView};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

/// A narrow terminal clips the summary line, and the clipped row still opens
/// the list, because the row keeps its whole wording for the tail to find.
#[test]
fn test_click_narrow_summary_opens() {
    let mut app = working_app();
    app.sessions.current.todos.items = (0..6)
        .map(|i| TodoView {
            content: format!("task {i}"),
            active_form: None,
            status: TodoStatus::Pending,
        })
        .collect();
    drop(render_text(&app, 16, 24));
    let target = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .rposition(|(_, text)| text.contains("hidden:"))
        .expect("the clipped summary row is on screen");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y + target as u16,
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
    assert!(
        app.sessions.current.todos.expanded,
        "a click on the truncated summary still opens the list"
    );
}

/// The collapsed view fills its slots by lifecycle priority, so a list of
/// three can still hide a row (one active item plus two pending ones shows
/// two). The summary row that says so must open the list, not answer a hint
/// with nothing.
#[test]
fn test_click_budget_summary() {
    let mut app = working_app();
    app.sessions.current.todos.items = vec![
        TodoView {
            content: "now".into(),
            active_form: Some("doing now".into()),
            status: TodoStatus::InProgress,
        },
        TodoView {
            content: "next".into(),
            active_form: None,
            status: TodoStatus::Pending,
        },
        TodoView {
            content: "later".into(),
            active_form: None,
            status: TodoStatus::Pending,
        },
    ];
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("hidden:"),
        "one row is hidden and the summary says so:\n{out}"
    );
    let target = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("hidden:"))
        .expect("the summary row is on screen");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y + target as u16,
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
    assert!(
        app.sessions.current.todos.expanded,
        "the summary row opens the list it advertises"
    );
}

/// Clicking the header when all items fit (<= collapsed_max) must not expand the list.
#[test]
fn test_click_unexpandable_header() {
    let mut app = working_app();
    app.sessions.current.todos.items = vec![
        TodoView {
            content: "task 0".into(),
            active_form: None,
            status: TodoStatus::Completed,
        },
        TodoView {
            content: "task 1".into(),
            active_form: None,
            status: TodoStatus::Completed,
        },
        TodoView {
            content: "task 2".into(),
            active_form: None,
            status: TodoStatus::InProgress,
        },
    ];
    drop(render_text(&app, 80, 24));
    let header = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("Checklist ("))
        .expect("the header row is on screen");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let down = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x + 2,
        row: rect.y + header as u16,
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
    assert!(
        !app.sessions.current.todos.expanded,
        "clicking a 3-item checklist header must not expand it"
    );
    let out = render_text(&app, 80, 24);
    let header = out
        .lines()
        .find(|line| line.contains("Checklist ("))
        .expect("the header row stays on screen");
    assert!(
        !header
            .trim_end()
            .ends_with(detect_glyph_set().collapse_mark()),
        "the 3-item header must not show collapse hint: {header}"
    );
}
