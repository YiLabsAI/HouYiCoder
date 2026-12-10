//! Input-editor key behavior on the working screen: cursor movement across
//! graphemes and wrapped lines, whole-text jumps, and line-kill. The wrapped
//! movement reads the column count the draw pass feeds back, so the cursor
//! walks the same wrap the render shows.

use super::handle_input;
use crate::app::handle_key;
use crate::composition;
use crate::input::InputMode;
use crate::state::enums::StatusTab;
use crate::state::{App, Pane, Screen};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// An app on the working screen with the transcript pane focused.
fn working_app() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app
}

/// Left and Right move the cursor one grapheme at a time within the text,
/// rather than jumping to a line or pane boundary.
#[test]
fn test_left_right_move_cursor() {
    let mut app = working_app();
    app.ui.input.editor.set("ab".to_string());
    handle_input(&mut app, key(KeyCode::Left));
    assert_eq!(
        app.ui.input.editor.cursor(),
        1,
        "Left moves one grapheme back"
    );
    handle_input(&mut app, key(KeyCode::Right));
    assert_eq!(
        app.ui.input.editor.cursor(),
        2,
        "Right moves one grapheme forward"
    );
}

/// Ctrl+A and Ctrl+E park at the whole text's start and end readline-style,
/// ignoring the wrapped-line boundaries Home and End respect.
#[test]
fn test_ctrl_jump_whole_text() {
    let mut app = working_app();
    app.ui.input.editor.set("hello".to_string());
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
    );
    assert_eq!(app.ui.input.editor.cursor(), 0, "Ctrl+A parks at the start");
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
    );
    assert_eq!(app.ui.input.editor.cursor(), 5, "Ctrl+E parks at the end");
}

/// Up/Down move the cursor across wrapped input lines using the column count
/// the draw pass fed back, so the cursor walks the same wrap the render shows
/// rather than jumping to the text start.
#[test]
fn test_up_down_walk_wrap() {
    let mut app = working_app();
    app.ui.input.editor.set("word ".repeat(40));
    let bottom = app.ui.input.editor.cursor();
    handle_input(&mut app, key(KeyCode::Up));
    let up = app.ui.input.editor.cursor();
    handle_input(&mut app, key(KeyCode::Down));
    let down = app.ui.input.editor.cursor();
    assert!(up < bottom, "Up walks toward the top of the wrap");
    assert!(down > up, "Down walks back toward the bottom");
}

/// Home/End land on the current wrapped line's start and end when the text
/// wraps, instead of the whole text's boundaries, so the cursor follows the
/// same wrap the render draws.
#[test]
fn test_home_end_wrap_line() {
    let mut app = working_app();
    app.ui.input.editor.set("word ".repeat(40));
    let end = app.ui.input.editor.cursor();
    handle_input(&mut app, key(KeyCode::Home));
    let home = app.ui.input.editor.cursor();
    assert!(
        home > 0,
        "Home lands on the wrapped line start, not the text start"
    );
    assert!(home < end, "Home leaves the text end");
    handle_input(&mut app, key(KeyCode::End));
    assert_eq!(
        app.ui.input.editor.cursor(),
        end,
        "End returns to the wrapped line end"
    );
}

/// Ctrl+U deletes backward to the wrapped line's start, leaving the earlier
/// wrapped lines in the box rather than clearing the whole buffer.
#[test]
fn test_ctrl_u_kills_line() {
    let mut app = working_app();
    app.ui.input.editor.set("word ".repeat(40));
    let before = app.ui.input.editor.value().len();
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert!(
        app.ui.input.editor.value().len() < before,
        "Ctrl+U deletes to the wrapped line start"
    );
}

/// Ctrl+U at the start of a wrapped line has nothing behind it to delete, so
/// the readline meaning alone leaves the key dead at exactly the moment the
/// draft should go. It clears the field instead, which is the whole-buffer
/// reset the multi-line prompt needed.
#[test]
fn test_ctrl_u_clears_whole() {
    let mut app = working_app();
    app.ui
        .input
        .editor
        .set("first line\nsecond line".to_string());
    app.ui.input.editor.move_to(0);
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert!(
        app.ui.input.editor.is_empty(),
        "a dead backward kill clears the field: {:?}",
        app.ui.input.editor.value()
    );
}

/// The readline meaning still wins where it applies: with text behind the
/// cursor the key deletes back to the line start and leaves the earlier lines
/// alone. Without this the escalation above would be a whole-buffer clear.
#[test]
fn test_ctrl_u_readline_offset() {
    let mut app = working_app();
    app.ui.input.editor.set("keep me\ndrop this".to_string());
    app.ui
        .input
        .editor
        .move_to("keep me\n".len() + "drop ".len());
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert_eq!(
        app.ui.input.editor.value(),
        "keep me\nthis",
        "only the text between the line start and the cursor goes"
    );
}

/// Ctrl+K deletes forward to the end of the wrapped line and keeps the
/// newline, so the line shortens rather than the following line moving up
/// into it.
#[test]
fn test_ctrl_k_kills_forward() {
    let mut app = working_app();
    app.ui.input.editor.set("keep this\ndrop that".to_string());
    app.ui
        .input
        .editor
        .move_to("keep this\n".len() + "drop".len());
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
    );
    assert_eq!(
        app.ui.input.editor.value(),
        "keep this\ndrop",
        "the rest of the line goes and the next line stays put"
    );
}

/// The two kills are complements: Ctrl+U takes what is behind the cursor on
/// the line and Ctrl+K takes what is ahead of it, both leaving the other
/// lines untouched.
#[test]
fn test_kill_pair_partitions_line() {
    let mut app = working_app();
    app.ui.input.editor.set("before\nafter".to_string());
    app.ui.input.editor.move_to(0);
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
    );
    assert_eq!(
        app.ui.input.editor.value(),
        "\nafter",
        "Ctrl+K emptied the first line and kept the second"
    );
}

/// ATTACK: the caret at the very first column of a multi-line draft. Readline
/// Ctrl+U has nothing behind it there, and the escalation must clear the whole
/// buffer rather than leaving the draft untouched.
#[test]
fn test_ctrl_u_clears_buffer() {
    let mut app = working_app();
    app.ui
        .input
        .editor
        .set("first line\nsecond line".to_string());
    app.ui.input.editor.move_to(0);
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert!(
        app.ui.input.editor.is_empty(),
        "Ctrl+U at column zero clears the buffer: {:?}",
        app.ui.input.editor.value()
    );
}

/// The caret at the start of a middle line deletes the newline behind it and
/// nothing else. The line above holds text the user did not point at, so a
/// whole-buffer clear here would throw that work away; the escalation to a
/// full clear belongs to offset zero, where nothing is behind the cursor.
#[test]
fn test_ctrl_u_keeps_above() {
    let mut app = working_app();
    app.ui.input.editor.set("keep me\ndrop this".to_string());
    app.ui.input.editor.move_to("keep me\n".len());
    handle_input(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert_eq!(
        app.ui.input.editor.value(),
        "keep medrop this",
        "the text above survives; only the newline behind the cursor goes"
    );
}

/// A leading dollar plus a space in Chat mode enters DirectShell and consumes
/// the prefix; a dollar followed by a digit stays Chat.
#[test]
fn test_dollar_space_enters_shell() {
    let mut app = working_app();
    app.ui.input.editor.set("$".to_string());
    handle_input(&mut app, key(KeyCode::Char(' ')));
    assert_eq!(app.ui.input.mode, InputMode::DirectShell);
    let mut app = working_app();
    app.ui.input.editor.set("$".to_string());
    handle_input(&mut app, key(KeyCode::Char('1')));
    assert_eq!(app.ui.input.mode, InputMode::Chat);
}

/// A pasted dollar plus a space enters DirectShell mode the same way a typed one
/// does, so paste does not bypass the mode switch.
#[test]
fn test_paste_enters_shell_mode() {
    let mut app = working_app();
    app.apply_paste_token("$ cargo test");
    assert_eq!(app.ui.input.mode, InputMode::DirectShell);
    assert_eq!(app.ui.input.editor.value(), "cargo test");
}

/// A control chord that nothing claims inserts nothing. Without the guard the
/// raw character reaches the editor, so pressing a shortcut the product does
/// not bind corrupts the draft.
#[test]
fn test_ctrl_chord_ignored() {
    let mut app = working_app();
    app.ui.input.editor.set("my prompt".to_string());
    for code in ['y', 'v', 'q', 'j'] {
        handle_input(
            &mut app,
            KeyEvent::new(KeyCode::Char(code), KeyModifiers::CONTROL),
        );
    }
    assert_eq!(
        app.ui.input.editor.value(),
        "my prompt",
        "an unbound control chord leaves the draft as it was"
    );
}

/// Pressing or holding Down on the reading tabs of the status pane keeps the
/// status pane open instead of falling through to the composer and opening the
/// background-tasks pane, and hidden draft text is left untouched by editor
/// keys while the pane replaces the input box.
#[test]
fn test_status_down_keeps_pane() {
    let mut app = working_app();
    app.sessions
        .current
        .capabilities
        .tasks
        .replace_all(vec![BackgroundTaskSnapshot {
            id: BackgroundTaskId(1),
            status: BackgroundTaskStatus::Running,
            command: "cargo test".into(),
            elapsed_ms: 2_000,
            exit_code: None,
        }]);
    app.ui.navigation.pane = Pane::Status;

    for tab in [StatusTab::Status, StatusTab::Usage] {
        app.ui.navigation.status_pane.tab = tab;
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(
            &mut app,
            KeyEvent::new_with_kind(KeyCode::Down, KeyModifiers::NONE, KeyEventKind::Repeat),
        );
        assert_eq!(
            app.ui.navigation.pane,
            Pane::Status,
            "Down on {tab:?} must not leave the status pane"
        );
    }

    app.ui.input.editor.set("unsent draft".to_string());
    app.ui.navigation.status_pane.tab = StatusTab::Status;
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
    );
    assert_eq!(
        app.ui.input.editor.value(),
        "unsent draft",
        "Ctrl+U on a pane that hides the input box must not erase the hidden draft"
    );
}
