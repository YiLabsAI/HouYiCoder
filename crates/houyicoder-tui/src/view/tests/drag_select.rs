//! Regression tests for drag selection: a completed drag must not feed the
//! multi-click chain, edge auto-scroll during a drag must move one line (not
//! a page), and the highlight plus copy must track content rows when the
//! viewport shifts between mouse events (tail-follow append).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::Color;
use std::sync::{Arc, Mutex};

use crate::app::handle_key;
use crate::app::handle_mouse;
use crate::brief::tool_call_brief;
use crate::composition;
use crate::pending_prompt::PendingPrompt;
use crate::records::Approval;
use crate::records::{ToolOutcome, TranscriptLine};
use crate::rows::snapshot::TextRows;
use crate::selection::RecordingClipboard;
use crate::state::App;
use crate::state::Screen;
use crate::test_harness::{render_buffer, render_text};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::envelope::RequestId;

/// App with n numbered system lines, rendered once so rect/rows/scroll cells
/// are published. Returns the app plus the clipboard capture handle.
fn app_with_lines(n: usize) -> (App, Arc<Mutex<Vec<String>>>) {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..n {
        app.system_line(format!("history line {i:02}"));
    }
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let _out = render_text(&app, 80, 24);
    (app, captured)
}

/// Screen row of the all-rows index under the current scroll offset.
fn screen_y(app: &App, ri: usize) -> u16 {
    let rect = app.ui.frame.layout.transcript_rect.get();
    let top = app.whole_scroll().top_offset();
    rect.y + (ri.saturating_sub(top)) as u16
}

/// Index into last_all_rows of the row containing the needle.
fn row_index(app: &App, needle: &str) -> usize {
    app.ui
        .frame
        .layout
        .last_all_rows
        .borrow()
        .iter()
        .position(|(_, s)| s.contains(needle))
        .expect("needle row present")
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

/// A full drag gesture, then an immediate second press at the same cell:
/// the second gesture must start a fresh char-mode selection, not escalate
/// to word-select via the multi-click chain (the user report: repeated drag
/// attempts select whole words/lines they never asked for).
#[test]
fn test_redrag_stays_char_mode() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript =
        vec![TranscriptLine::Agent("alpha bravo charlie".into())].into();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let y = screen_y(&app, row_index(&app, "alpha"));
    let x0 = rect.x + 8;
    // First gesture: press, drag right, release. A real drag.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x0, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), x0 + 4, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), x0 + 4, y),
    );
    // Second gesture right away at the same cell (within the multi-click
    // window). It must be a fresh char-mode drag: no word/line span, anchor
    // exactly at the press column.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x0, y),
    );
    assert!(
        app.ui.selection.transcript.span_origin.is_none(),
        "press after a completed drag must not escalate to word-select"
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), x0 + 2, y),
    );
    let (ax, _) = app.ui.selection.transcript.anchor.expect("anchor set");
    assert_eq!(
        ax, x0,
        "char-mode anchor must sit at the press column, not a word bound"
    );
}

/// Dragging onto the top edge row of the transcript must scroll exactly one
/// line and keep anchor/focus content rows consistent with the new offset.
/// The old behavior paged a full viewport mid-drag and mapped the focus with
/// the pre-scroll offset (selection jumped wildly).
#[test]
fn test_edge_drag_scrolls_line() {
    let (mut app, _captured) = app_with_lines(40);
    let rect = app.ui.frame.layout.transcript_rect.get();
    app.park_scroll_at(10);
    let _out = render_text(&app, 80, 24);
    assert_eq!(app.whole_scroll().top_offset(), 10);
    // Press mid-viewport, then drag onto the top edge row.
    handle_mouse(
        &mut app,
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            rect.x + 2,
            rect.y + 3,
        ),
    );
    assert_eq!(app.ui.selection.transcript.anchor.map(|(_, r)| r), Some(13));
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), rect.x + 2, rect.y),
    );
    let after = app.whole_scroll().top_offset();
    assert_eq!(after, 9, "edge drag must scroll one line, not a page");
    assert_eq!(
        app.ui.selection.transcript.anchor.map(|(_, r)| r),
        Some(13),
        "anchor content row is fixed for the whole drag"
    );
    assert_eq!(
        app.ui.selection.transcript.focus.map(|(_, r)| r),
        Some(9),
        "focus content row must map through the post-scroll offset"
    );
}

/// A finished selection must keep highlighting the same content rows when
/// the tail-follow viewport shifts under it (agent appends lines between
/// mouse events). The old overlay painted cached screen rows, leaving the
/// highlight on whatever text scrolled into those rows.
#[test]
fn test_overlay_tracks_shifted_content() {
    let (mut app, _captured) = app_with_lines(40);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let ri = row_index(&app, "history line 35");
    let y = screen_y(&app, ri);
    assert!(
        y > rect.y && y < rect.y + rect.height.saturating_sub(1),
        "target row must be visible and off the scroll edges (y={y})"
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), rect.x + 6, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x + 6, y),
    );
    // Viewport shifts up by two rows while the selection is held.
    app.system_line("fresh tail line A");
    app.system_line("fresh tail line B");
    let buf = render_buffer(&app, 80, 24);
    let y_new = screen_y(&app, ri);
    assert_ne!(y, y_new, "append must shift the target row on screen");
    let sel_bg = Color::Indexed(24);
    let cell = buf.cell((rect.x + 1, y_new)).expect("target cell");
    assert_eq!(
        cell.bg, sel_bg,
        "highlight must follow the selected content row to its new screen row"
    );
    let stale = buf.cell((rect.x + 1, y)).expect("stale cell");
    assert_ne!(
        stale.bg, sel_bg,
        "the old screen row now shows different text and must not stay highlighted"
    );
}

/// Ctrl+C after the viewport shifted must copy the rows that were selected,
/// not the rows that scrolled into the old screen position. The old
/// extraction derived the focus row from the stale screen y plus the new
/// scroll offset, widening the copy onto unrelated rows.
#[test]
fn test_copy_tracks_shifted_content() {
    let (mut app, captured) = app_with_lines(40);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let ri = row_index(&app, "history line 35");
    let y = screen_y(&app, ri);
    assert!(
        y > rect.y && y < rect.y + rect.height.saturating_sub(1),
        "target row must be visible and off the scroll edges (y={y})"
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), rect.x + 20, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x + 20, y),
    );
    let first = captured.lock().expect("captured").clone();
    assert_eq!(first.len(), 1, "one copy on release: {first:?}");
    assert!(first[0].contains("history line 35"), "got: {first:?}");
    // Viewport shifts, then an explicit Ctrl+C re-copy of the held selection.
    app.system_line("fresh tail line A");
    app.system_line("fresh tail line B");
    let _out = render_text(&app, 80, 24);
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    let got = captured.lock().expect("captured").clone();
    assert_eq!(got.len(), 2, "ctrl+c copies again: {got:?}");
    assert_eq!(
        got[1], first[0],
        "re-copy must return the originally selected row, not shifted rows"
    );
}

/// A foldable call whose rows sit above the target line, so opening or closing
/// its group changes how many rows the target stands past.
fn tool_line(call_id: &str) -> TranscriptLine {
    TranscriptLine::Tool {
        name: "bash".into(),
        tool: "bash".into(),
        status: tool_call_brief("bash", &serde_json::json!({ "command": "echo hi" })),
        invocation: "echo hi".into(),
        outcome: ToolOutcome::Success,
        call_id: call_id.into(),
        background_task: None,
        body: "hi".into(),
        is_diff: false,
    }
}

/// The selection highlight paints with this background.
const SELECTION_BG: Color = Color::Indexed(24);

/// A transcript whose foldable call sits above the line "target words here",
/// rendered with the group closed. Returns the app, the transcript rect, and
/// the target's row while the group is closed, so a caller that opens the
/// group can tell which way the target moved.
fn app_group_above_target() -> (App, Rect, usize) {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("go".into()),
        tool_line("c1"),
        TranscriptLine::Agent("target words here".into()),
    ]
    .into();
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let closed = row_index(&app, "target words");
    (app, rect, closed)
}

/// A selection is held by the rows it covers, not by their numbers. Closing a
/// group above it removes rows, so every row number below the group moves; the
/// highlight must stay on the selected words at their new position instead of
/// sliding onto whatever took the old numbers.
#[test]
fn test_overlay_follows_collapse() {
    let (mut app, rect, opened) = app_group_above_target();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    // Open the group: its call rows now stand between the prompt and the
    // target.
    app.ui.transcript_view.toggle_fold("c1#0".into());
    let _out = render_text(&app, 80, 24);
    let ri = row_index(&app, "target words");
    assert!(ri > opened, "opening the group pushes the target down");
    let y = screen_y(&app, ri);
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x + 2, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), rect.x + 8, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x + 8, y),
    );
    let first = captured.lock().expect("captured").clone();
    assert_eq!(first.len(), 1, "the release copies what was selected");
    // Close the group while the selection is held.
    app.ui.transcript_view.toggle_fold("c1#0".into());
    let buf = render_buffer(&app, 80, 24);
    let moved = row_index(&app, "target words");
    assert!(moved < ri, "closing the group pulls the target back up");
    let y_new = screen_y(&app, moved);
    let cell = buf.cell((rect.x + 3, y_new)).expect("target cell");
    assert_eq!(
        cell.bg, SELECTION_BG,
        "the highlight must stay on the selected words at their new row"
    );
    let stale = buf.cell((rect.x + 3, y)).expect("old cell");
    assert_ne!(
        stale.bg, SELECTION_BG,
        "the old screen row holds other text and must not stay highlighted"
    );
    // The same names must drive extraction: a re-copy returns the text the
    // user selected, not the rows that took its numbers.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    let got = captured.lock().expect("captured").clone();
    assert_eq!(got.len(), 2, "ctrl+c copies again: {got:?}");
    assert_eq!(
        got[1], first[0],
        "the re-copy must return the originally selected words"
    );
}

/// The rows a release copies come from the lines the drag selected. A group
/// that closes between the last drag step and the release removes rows above,
/// so a release that still reads the old numbers would copy a different line.
#[test]
fn test_release_follows_collapse() {
    let (mut app, rect, opened) = app_group_above_target();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    app.ui.transcript_view.toggle_fold("c1#0".into());
    let _out = render_text(&app, 80, 24);
    let ri = row_index(&app, "target words");
    assert!(ri > opened, "opening the group pushes the target down");
    let y = screen_y(&app, ri);
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x + 2, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), rect.x + 20, y),
    );
    app.ui.transcript_view.toggle_fold("c1#0".into());
    // The render publishes the closed group's rows; the release reads those.
    let _out = render_text(&app, 80, 24);
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x + 20, y),
    );
    let got = captured.lock().expect("captured").clone();
    assert_eq!(got.len(), 1, "the release copies once: {got:?}");
    assert_eq!(
        got[0], "target words here",
        "the release must copy exactly the dragged line, not the rows that \
         took its numbers: {got:?}"
    );
}

/// The mirror of the collapse case: a selection made while the group is
/// closed must follow the words DOWN when the group above opens and pushes
/// rows in. An anchor kept as a bare row number stays on the old number while
/// the words move past it.
#[test]
fn test_overlay_follows_expand() {
    let (mut app, rect, closed) = app_group_above_target();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let y = screen_y(&app, closed);
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x + 2, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), rect.x + 8, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x + 8, y),
    );
    let first = captured.lock().expect("captured").clone();
    assert_eq!(first.len(), 1, "the release copies what was selected");
    // Open the group while the selection is held.
    app.ui.transcript_view.toggle_fold("c1#0".into());
    let buf = render_buffer(&app, 80, 24);
    let moved = row_index(&app, "target words");
    assert!(moved > closed, "opening the group pushes the target down");
    let y_new = screen_y(&app, moved);
    assert_ne!(y, y_new, "the push must move the target on screen");
    let cell = buf.cell((rect.x + 3, y_new)).expect("target cell");
    assert_eq!(
        cell.bg, SELECTION_BG,
        "the highlight must follow the selected words to their new row"
    );
    let stale = buf.cell((rect.x + 3, y)).expect("old cell");
    assert_ne!(
        stale.bg, SELECTION_BG,
        "the old screen row now shows a group body and must not be highlighted"
    );
    // The same names must drive extraction: a re-copy returns the text the
    // user selected, not the rows that took its numbers.
    handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    let got = captured.lock().expect("captured").clone();
    assert_eq!(got.len(), 2, "ctrl+c copies again: {got:?}");
    assert_eq!(
        got[1], first[0],
        "the re-copy must return the originally selected words"
    );
}

/// A double click selects a whole word on its press, and no drag step follows
/// to name the ends again. A group that closes while the button is still down
/// must still leave the highlight on that word at its new row.
#[test]
fn test_word_select_follows_collapse() {
    let (mut app, rect, opened) = app_group_above_target();
    app.ui.transcript_view.toggle_fold("c1#0".into());
    let _out = render_text(&app, 80, 24);
    let ri = row_index(&app, "target words");
    assert!(ri > opened, "opening the group pushes the target down");
    let word_col = {
        let rows = app.ui.frame.layout.last_all_rows.borrow();
        rows.text_at(ri)
            .expect("the target row is resident")
            .1
            .find("target")
            .expect("the word is on its row") as u16
    };
    let x = rect.x + word_col + 1;
    let y = screen_y(&app, ri);
    // First click: place the caret. Second click: select the word.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    app.ui.transcript_view.toggle_fold("c1#0".into());
    let buf = render_buffer(&app, 80, 24);
    let moved = row_index(&app, "target words");
    assert!(moved < ri, "closing the group pulls the target back up");
    let y_new = screen_y(&app, moved);
    let cell = buf.cell((rect.x + word_col, y_new)).expect("target cell");
    assert_eq!(
        cell.bg, SELECTION_BG,
        "the word highlight must follow its line to the new row"
    );
    let stale = buf.cell((rect.x + word_col, y)).expect("old cell");
    assert_ne!(
        stale.bg, SELECTION_BG,
        "the old screen row holds other text and must not stay highlighted"
    );
}

/// Regression: clicking ONE ThoughtFor row must expand ONLY that one's
/// reasoning, not every ThoughtFor in the transcript. Each row trails the
/// expand marker, and a click also toggles (both inputs expand and
/// collapse), so one click must not expand them all. Two ThoughtFor rows with
/// distinct reasoning, click the first, and only its reasoning key may land
/// in the thinking set.
#[test]
fn test_click_thoughtfor_expands_one() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let r1 = "reasoning for turn one".to_string();
    let r2 = "reasoning for turn two".to_string();
    app.sessions.current.transcript = vec![
        TranscriptLine::User("q1".into()),
        TranscriptLine::Agent("a1".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(2_000),
            reasoning: Some(r1.clone()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
        TranscriptLine::User("q2".into()),
        TranscriptLine::Agent("a2".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(5_000),
            reasoning: Some(r2.clone()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t2".into(),
        },
    ]
    .into();
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    // Find the FIRST ThoughtFor row's visible index + screen y.
    let rows = app.ui.frame.layout.last_transcript_rows.borrow();
    let ri = rows
        .iter()
        .position(|(_, t)| t.contains("Thought for 2s"))
        .expect("first ThoughtFor row rendered");
    drop(rows);
    let y = rect.y + ri as u16;
    let x = rect.x;
    // Click (Down + Up) the first ThoughtFor row.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert_eq!(
        app.ui.transcript_view.expanded.thinking.len(),
        1,
        "clicking one ThoughtFor must expand only one, got: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "the clicked row's turn_id should be expanded: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
    assert!(
        !app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t2".into()),
        "the other row's turn_id must NOT expand: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
}

/// Regression: a ThoughtFor with reasoning=None (rendered without the
/// "(ctrl+o to ...)" hint) before one with reasoning=Some must not break
/// click-expand on the Some row. The click-path counter used to count ALL
/// "Thought for" rows (incl. None) while the transcript scan only iterated
/// reasoning: Some — the mismatch made the click return false + swallow the
/// gesture. Now the counter skips None rows (they carry no "ctrl+o" hint).
#[test]
fn test_click_thoughtfor_none_reasoning() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("q1".into()),
        TranscriptLine::Agent("a1".into()),
        // No reasoning: renders as "Thought for 3s" with no (ctrl+o) hint.
        TranscriptLine::ThoughtFor {
            ms: Some(3_000),
            reasoning: None,
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
        TranscriptLine::User("q2".into()),
        TranscriptLine::Agent("a2".into()),
        // Has reasoning: renders with the expand marker.
        TranscriptLine::ThoughtFor {
            ms: Some(5_000),
            reasoning: Some("real reasoning for turn two".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t2".into(),
        },
    ]
    .into();
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let rows = app.ui.frame.layout.last_transcript_rows.borrow();
    // The Some row's header trails the expand marker; the None row does not.
    let ri = rows
        .iter()
        .position(|(_, t)| {
            t.contains("Thought for 5s") && t.contains(detect_glyph_set().expand_mark())
        })
        .expect("the reasoning=Some ThoughtFor row rendered with a hint");
    drop(rows);
    let y = rect.y + ri as u16;
    let x = rect.x;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t2".into()),
        "clicking the reasoning=Some ThoughtFor (after a None one) must expand it: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
    assert!(
        !app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "the None-reasoning row has nothing to expand: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
}

/// Regression: a summary row whose duration was never measured must expand
/// its reasoning on a click. The click gate matched the rendered row text
/// against a prefix naming a duration, so this row (which cannot state one)
/// fell through to the collapse branch and the gesture was swallowed, while
/// the same summary with a duration expanded. The gate now reads the handle
/// the draw published, which a row carries exactly when it offers a toggle.
#[test]
fn test_click_thought_no_duration() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("q1".into()),
        TranscriptLine::Agent("a1".into()),
        TranscriptLine::ThoughtFor {
            ms: None,
            reasoning: Some("a turn whose duration was never measured".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
        TranscriptLine::ThoughtFor {
            ms: Some(4_000),
            reasoning: None,
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t2".into(),
        },
    ]
    .into();
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let ri = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, t)| t.contains("Thought") && t.contains(detect_glyph_set().expand_mark()))
        .expect("the unmeasured summary row rendered with its hint");
    let x = rect.x;
    let y = rect.y + ri as u16;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "a summary with no duration still expands its reasoning: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
    // The next summary carries no reasoning at all, so it offers no toggle:
    // the same gesture must leave the expand state alone.
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let ri = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, t)| t.contains("Thought for 4s"))
        .expect("the second summary row rendered");
    let y = rect.y + ri as u16;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        !app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t2".into()),
        "a summary with nothing to show publishes no handle: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
}

/// Regression: when an earlier ThoughtFor (reasoning=Some) has scrolled OFF
/// the top of the viewport and a later one is visible, clicking the visible
/// one must expand IT, not the off-screen one. The old click path counted
/// "Nth visible expandable ThoughtFor" then matched it to "Nth in the FULL
/// transcript" — with t1 off-screen the visible count was 1 (only t2) but the
/// full-transcript count matched t1 (the first), so a click on the visible
/// bottom row expanded the off-screen top row ("point at bottom, expand at
/// top"). The fix publishes the visible turn ids so the click resolves straight
/// to the visible row's turn_id.
#[test]
fn test_click_thoughtfor_scrolled_off() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let mut transcript = vec![
        TranscriptLine::User("q1".into()),
        TranscriptLine::Agent("a1".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(2_000),
            reasoning: Some("off-screen reasoning turn one".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
    ];
    // Padding so t1 scrolls off the top when the viewport shows the tail.
    for _ in 0..15 {
        transcript.push(TranscriptLine::Agent(
            "filler line to push t1 off-screen".into(),
        ));
    }
    transcript.push(TranscriptLine::ThoughtFor {
        ms: Some(5_000),
        reasoning: Some("visible reasoning turn two".into()),
        turn_ms: None,
        completed_at_ms: None,
        turn_id: "t2".into(),
    });
    app.sessions.current.transcript = transcript.into();
    // Small height so the tail viewport shows only t2 (t1 scrolled off top).
    let _out = render_text(&app, 80, 8);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let rows = app.ui.frame.layout.last_transcript_rows.borrow();
    let ri = rows
        .iter()
        .position(|(_, t)| {
            t.contains("Thought for 5s") && t.contains(detect_glyph_set().expand_mark())
        })
        .expect("the visible (tail) ThoughtFor t2 rendered with a hint");
    // t1 must NOT be in the visible rows (it scrolled off the top).
    assert!(
        !rows.iter().any(|(_, t)| t.contains("Thought for 2s")),
        "t1 should be scrolled off the viewport: {:?}",
        rows.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>()
    );
    drop(rows);
    let y = rect.y + ri as u16;
    let x = rect.x;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t2".into()),
        "clicking the visible t2 must expand t2: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
    assert!(
        !app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "the off-screen t1 must NOT expand from a click on t2: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
}

/// Two ThoughtFor rows with the same reasoning text (two turns happened to
/// produce identical reasoning) must still expand independently. The thinking
/// set is keyed by row identity rather than reasoning text: keying by the
/// text collides, and one click would expand both rows.
#[test]
fn test_same_reason_thoughts_independent() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let shared = "the model reasoned the same way twice".to_string();
    app.sessions.current.transcript = vec![
        TranscriptLine::User("q1".into()),
        TranscriptLine::Agent("a1".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(2_000),
            reasoning: Some(shared.clone()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
        TranscriptLine::User("q2".into()),
        TranscriptLine::Agent("a2".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(5_000),
            reasoning: Some(shared.clone()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t2".into(),
        },
    ]
    .into();
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let rows = app.ui.frame.layout.last_transcript_rows.borrow();
    let ri = rows
        .iter()
        .position(|(_, t)| t.contains("Thought for 2s"))
        .expect("first ThoughtFor row rendered");
    drop(rows);
    let y = rect.y + ri as u16;
    let x = rect.x;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    // After clicking the FIRST ThoughtFor, only the first should show
    // expanded. Render + assert the second's hint still says "expand".
    let out = render_text(&app, 80, 24);
    let first_hint = out
        .matches(&format!(
            "Thought for 2s{}",
            detect_glyph_set().collapse_mark()
        ))
        .count();
    let second_expand_hint = out
        .matches(&format!(
            "Thought for 5s{}",
            detect_glyph_set().expand_mark()
        ))
        .count();
    assert_eq!(
        first_hint, 1,
        "first ThoughtFor should be expanded (collapse hint): {out}"
    );
    assert_eq!(
        second_expand_hint, 1,
        "second ThoughtFor must stay collapsed (expand hint), not expand too: {out}"
    );
}

/// A clean click on a line inside an expanded reasoning block collapses it,
/// and when the receipt row has scrolled above the viewport the collapse
/// brings the receipt back to the top.
#[test]
fn test_click_thought_body_collapses() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let reasoning = (0..40)
        .map(|i| format!("train of thought {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut transcript = vec![
        TranscriptLine::User("question".into()),
        TranscriptLine::Agent("answer".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(4_000),
            reasoning: Some(reasoning),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
    ];
    for i in 0..12 {
        transcript.push(TranscriptLine::Agent(format!("after line {i:02}")));
    }
    app.sessions.current.transcript = transcript.into();
    app.ui.transcript_view.toggle_thinking("t1".into());
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    app.scroll_transcript_up();
    let _out = render_text(&app, 80, 24);
    let rows = app.ui.frame.layout.last_transcript_rows.borrow();
    assert!(
        !rows.iter().any(|(_, t)| t.contains("Thought for 4s")),
        "the receipt row has scrolled above the viewport"
    );
    let body_ri = rows
        .iter()
        .position(|(_, t)| t.contains("train of thought"))
        .expect("a reasoning body row is visible");
    drop(rows);
    let y = rect.y + body_ri as u16;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x + 2, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x + 2, y),
    );
    assert!(
        !app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "a body click collapses the block"
    );
    let _out = render_text(&app, 80, 24);
    let rows = app.ui.frame.layout.last_transcript_rows.borrow();
    let receipt_ri = rows
        .iter()
        .position(|(_, t)| t.contains("Thought for 4s"))
        .expect("the receipt row is visible again");
    assert!(
        receipt_ri <= 1,
        "the collapse brings the receipt row back to the viewport top: {receipt_ri}"
    );
    assert!(!rows.iter().any(|(_, t)| t.contains("train of thought")));
}

/// Helper: an app whose transcript has a foldable two-call group that
/// collapses to one summary. Returns the app rendered once (collapsed state).
fn app_with_fold_group() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let tcall = |cid: &str, name: &str, brief: &str, oc: ToolOutcome| TranscriptLine::Tool {
        name: name.to_string(),
        tool: name.to_string(),
        status: brief.to_string(),
        invocation: brief.to_string(),
        outcome: oc,
        call_id: cid.to_string(),
        background_task: None,
        body: String::new(),
        is_diff: false,
    };
    let tresult = |cid: &str, body: &str, oc: ToolOutcome| TranscriptLine::Tool {
        name: "result".to_string(),
        tool: "result".to_string(),
        status: String::new(),
        invocation: String::new(),
        outcome: oc,
        call_id: cid.to_string(),
        background_task: None,
        body: body.to_string(),
        is_diff: false,
    };
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".to_string()),
        tcall("c1", "bash", "ls -la", ToolOutcome::Success),
        tresult("c1", "done", ToolOutcome::Success),
        tcall("c2", "read", "a.rs", ToolOutcome::Success),
        tresult("c2", "content", ToolOutcome::Success),
        TranscriptLine::Agent("all done".into()),
    ]
    .into();
    let _out = render_text(&app, 80, 24);
    app
}

/// Expand the first fold group by clicking its collapsed summary row.
/// Returns the group key ("c1#0") and re-renders so body rows are published.
/// A clean click is Down + Up at the same cell: the toggle is dispatched on
/// release, so a press alone no longer expands (a press always starts a
/// selection now, so the summary text is drag-selectable).
fn expand_first_group(app: &mut App) -> String {
    let fold_ri = app
        .ui
        .frame
        .keys
        .borrow()
        .fold_keys()
        .iter()
        .position(|k| k.is_some())
        .expect("a fold summary row exists");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let y = screen_y(app, fold_ri_to_all_rows_index(app, fold_ri));
    handle_mouse(
        app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x, y),
    );
    handle_mouse(app, mouse(MouseEventKind::Up(MouseButton::Left), rect.x, y));
    let _out = render_text(app, 80, 24);
    "c1#0".to_string()
}

/// Map a visible fold-row index (into the visible fold keys) back to its
/// last_all_rows index so screen_y can place it on screen.
fn fold_ri_to_all_rows_index(app: &App, fold_ri: usize) -> usize {
    let top = app.whole_scroll().top_offset();
    top + fold_ri
}

/// A clean click on a BODY row inside an expanded fold block collapses the
/// whole group (click anywhere in the expanded region collapses — an
/// editor-style expanded-block click target). The body row is NOT the
/// summary header, so the Down press starts a selection; the clean release
/// (no drag motion) flips to collapse instead of copy.
#[test]
fn test_click_body_collapses_group() {
    let mut app = app_with_fold_group();
    let key = expand_first_group(&mut app);
    assert!(
        app.ui.transcript_view.expanded.fold_groups.contains(&key),
        "group should be expanded after summary click"
    );
    // A body row (the bash call line) — NOT the summary header.
    let body_ri = row_index(&app, "Bash(ls");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let y = screen_y(&app, body_ri);
    // Clean click: Down + Up at the same cell (no drag motion).
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x, y),
    );
    assert!(
        !app.ui.transcript_view.expanded.fold_groups.contains(&key),
        "clean click on an expanded body row must collapse the group"
    );
}

/// A drag inside an expanded fold block selects + copies text and must NOT
/// collapse the group. Drag-select inside an
/// expanded block copies (the terminal selects natively under no mouse
/// capture; we own selection under mouse capture, so drag wins over
/// collapse).
#[test]
fn test_drag_expanded_block_copies() {
    let mut app = app_with_fold_group();
    // Recording clipboard so we can assert a copy fired.
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let key = expand_first_group(&mut app);
    let body_ri = row_index(&app, "Bash(ls");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let y = screen_y(&app, body_ri);
    // A real drag: press, move right, release at a different column.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), rect.x + 6, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), rect.x + 6, y),
    );
    let copied = captured.lock().expect("captured").clone();
    assert!(
        !copied.is_empty(),
        "drag in expanded block must copy (drag wins over collapse): {copied:?}"
    );
    assert!(
        app.ui.transcript_view.expanded.fold_groups.contains(&key),
        "drag must NOT collapse the expanded group"
    );
}

/// A drag that leaves the start cell and returns to it (anchor == focus
/// again, but drag_moved is true) must NOT collapse the expanded group. The
/// collapse guard requires a true clean click (no drag motion); a returned
/// drag falls through to finish_drag's clear path, matching the existing
/// click-only clear semantics.
#[test]
fn test_drag_return_keeps_group() {
    let mut app = app_with_fold_group();
    let key = expand_first_group(&mut app);
    let body_ri = row_index(&app, "Bash(ls");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let y = screen_y(&app, body_ri);
    let x0 = rect.x + 2;
    // Press on the body row, drag right, drag back to the start cell, release.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x0, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), x0 + 4, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), x0, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), x0, y),
    );
    assert!(
        app.ui.transcript_view.expanded.fold_groups.contains(&key),
        "a drag that returned to its start must not collapse the group"
    );
}

/// A drag on a collapsed fold summary row selects + copies its text instead
/// of toggling the group: the press always starts a selection, the toggle
/// fires only on a clean release. The summary text is selectable/copyable.
#[test]
fn test_drag_fold_summary_copies() {
    let mut app = app_with_fold_group();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let _out = render_text(&app, 80, 24);
    let fold_ri = app
        .ui
        .frame
        .keys
        .borrow()
        .fold_keys()
        .iter()
        .position(|k| k.is_some())
        .expect("a fold summary row exists");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let y = screen_y(&app, fold_ri_to_all_rows_index(&app, fold_ri));
    let x0 = rect.x;
    // A real drag: press on the summary, move right, release.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x0, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), x0 + 6, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), x0 + 6, y),
    );
    let copied = captured.lock().expect("captured").clone();
    assert!(
        !copied.is_empty(),
        "drag on the fold summary must copy its text, not toggle: {copied:?}"
    );
    assert!(
        !app.ui.transcript_view.expanded.fold_groups.contains("c1#0"),
        "a drag must not expand the group"
    );
}

/// The expanded fold block paints a gray bg over its body rows so the whole
/// region reads as one collapsible affordance (an editor-style
/// expanded-block selection region). A collapsed summary row keeps
/// the dim style — it is NOT part of an expanded region.
#[test]
fn test_expanded_block_paints_gray() {
    let mut app = app_with_fold_group();
    // Collapsed: the summary row is dim, NOT gray.
    let summary_ri = app
        .ui
        .frame
        .keys
        .borrow()
        .fold_keys()
        .iter()
        .position(|k| k.is_some())
        .expect("collapsed summary row exists");
    let buf = render_buffer(&app, 80, 24);
    let summary_y = screen_y(&app, summary_ri);
    let gray = Color::Indexed(238);
    let summary_cell = buf
        .cell((app.ui.frame.layout.transcript_rect.get().x + 1, summary_y))
        .expect("summary cell");
    assert_ne!(
        summary_cell.bg, gray,
        "collapsed summary must not carry the expanded-block gray bg"
    );
    // Expanded: body rows carry the gray bg.
    expand_first_group(&mut app);
    let body_ri = row_index(&app, "Bash(ls");
    let buf = render_buffer(&app, 80, 24);
    let body_y = screen_y(&app, body_ri);
    let body_cell = buf
        .cell((app.ui.frame.layout.transcript_rect.get().x + 2, body_y))
        .expect("body cell");
    assert_eq!(
        body_cell.bg, gray,
        "expanded-block body row must carry the gray bg"
    );
}

/// The approval card carries its own selection handler (the 4th, after
/// transcript/pane/status). A drag in the card starts a card-local
/// selection; release copies the card text. After dismissal the rect
/// resets to zero so clicks route to the transcript, not stale rows.
#[test]
fn test_approval_drag_resets() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: "rm -rf /tmp/x".into(),
            reason: "destructive".into(),
            source: None,
            delegation: None,
            containment_note: None,
            selected: 0,
            expanded: false,
            call_id: "c1".into(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let _out = render_text(&app, 80, 24);
    let arect = app.ui.frame.layout.approval_rect.get();
    assert!(
        arect.width > 0 && arect.height > 0,
        "approval card rect published: {arect:?}"
    );
    assert!(
        !app.ui.frame.layout.last_approval_rows.borrow().is_empty(),
        "approval rows stashed"
    );

    // Drag in the card starts an approval selection.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), arect.x, arect.y),
    );
    assert!(
        app.ui.selection.approval.is_dragging,
        "down in card starts approval drag"
    );
    handle_mouse(
        &mut app,
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            arect.x + 5,
            arect.y,
        ),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), arect.x + 5, arect.y),
    );
    assert!(
        !app.ui.selection.approval.is_dragging,
        "up ends the approval drag"
    );

    // After dismissal the rect resets to zero so clicks route to
    // transcript, not stale approval rows.
    app.sessions.current.prompt = None;
    let _out = render_text(&app, 80, 24);
    let stale = app.ui.frame.layout.approval_rect.get();
    assert_eq!(
        (stale.width, stale.height),
        (0, 0),
        "approval rect zeroed after dismissal: {stale:?}"
    );
}

/// A motion event with no button closes a drag whose release was lost, and the
/// transcript's stale clean click goes with it. The old code ran the release
/// from inside the leaf; the intent model means the router must apply what the
/// leaf returns, so this drives the real mouse path.
#[test]
fn test_moved_closes_stale_click() {
    let (mut app, _captured) = app_with_lines(40);
    let rect = app.ui.frame.layout.transcript_rect.get();
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x + 2, rect.y),
    );
    assert!(
        app.ui.selection.transcript.is_dragging,
        "the press started a drag"
    );

    handle_mouse(&mut app, mouse(MouseEventKind::Moved, rect.x + 2, rect.y));

    // A press alone leaves focus unset, so has_selection is already false; the
    // anchor and the drag flag are what the lost-release recovery clears.
    assert!(
        app.ui.selection.transcript.anchor.is_none(),
        "a lost release clears the click-only drag"
    );
    assert!(
        !app.ui.selection.transcript.is_dragging,
        "and ends the drag"
    );
}

/// A clean click on a tool result's fold hint (the … +N lines row) toggles
/// the result open, and a second click closes it. The fold hint carries the
/// call id so the click router reaches the result the way Ctrl+O does. A drag
/// across the same rows selects and copies the text instead of toggling.
#[test]
fn test_click_result_hint_toggles() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![TranscriptLine::Tool {
        name: "result".into(),
        tool: "result".into(),
        status: String::new(),
        invocation: String::new(),
        outcome: ToolOutcome::Success,
        call_id: "r1".into(),
        background_task: None,
        body: (0..10)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n"),
        is_diff: false,
    }]
    .into();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    let ri = row_index(&app, "+7 lines");
    let y = screen_y(&app, ri);
    let x = rect.x;
    // Clean click opens the result.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        app.ui.transcript_view.expanded.results.contains("r1"),
        "clicking the fold hint expands the result"
    );
    // A second clean click closes it.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        !app.ui.transcript_view.expanded.results.contains("r1"),
        "a second click collapses the result"
    );
    // A drag across the rows selects and copies instead of toggling.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), x + 6, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), x + 6, y),
    );
    assert!(
        !app.ui.transcript_view.expanded.results.contains("r1"),
        "a drag does not toggle the result"
    );
    assert!(
        !captured.lock().unwrap().is_empty(),
        "a drag copies the selected text"
    );
}

/// A clean click on the approval card's argument-block fold hint toggles the
/// card open the way Ctrl+O does, and a second click closes it. A drag across
/// the card selects and copies the text instead of toggling.
#[test]
fn test_click_approval_hint_toggles() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let long_args = (0..150)
        .map(|i| format!("arg-{i:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: long_args,
            reason: "destructive".into(),
            source: None,
            delegation: None,
            containment_note: None,
            selected: 0,
            expanded: false,
            call_id: "c1".into(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let _out = render_text(&app, 100, 40);
    let arect = app.ui.frame.layout.approval_rect.get();
    let ri = app
        .ui
        .frame
        .layout
        .last_approval_rows
        .borrow()
        .iter()
        .position(|(_, t)| t.contains("more lines"))
        .expect("approval fold hint rendered");
    let y = arect.y + ri as u16;
    let x = arect.x;
    // Clean click opens the argument block.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        app.approval_mut().unwrap().expanded,
        "clicking the fold hint expands the approval card"
    );
    // Re-render the expanded card so the second click hits the live expanded
    // layout rather than the stale pre-expansion rows.
    let expanded_out = render_text(&app, 100, 40);
    assert!(
        expanded_out.contains("show less"),
        "expanded card shows collapse hint: {expanded_out}"
    );
    // A second clean click at the same spot closes it.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(&mut app, mouse(MouseEventKind::Up(MouseButton::Left), x, y));
    assert!(
        !app.approval_mut().unwrap().expanded,
        "a second click collapses the approval card"
    );
    // A drag across the card selects and copies instead of toggling.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), x, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Drag(MouseButton::Left), x + 6, y),
    );
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Up(MouseButton::Left), x + 6, y),
    );
    assert!(
        !app.approval_mut().unwrap().expanded,
        "a drag does not toggle the approval card"
    );
    assert!(
        !captured.lock().unwrap().is_empty(),
        "a drag copies the selected card text"
    );
}

/// The wheel over the expanded approval card moves its argument window and
/// leaves the option cursor alone.
#[test]
fn test_wheel_scrolls_approval_args() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let command: Vec<String> = (0..60).map(|i| format!("echo item-{i}")).collect();
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&serde_json::json!({ "command": command.join("\n") }))
                .unwrap(),
            reason: "test".into(),
            selected: 0,
            expanded: true,
            call_id: "c1".into(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let initial = render_text(&app, 100, 40);
    assert!(initial.contains("echo item-0"), "{initial}");
    assert!(initial.contains("PgUp/PgDn scroll"), "{initial}");
    let arect = app.ui.frame.layout.approval_rect.get();
    let x = arect.x + 2;
    let y = arect.y + 1;
    handle_mouse(&mut app, mouse(MouseEventKind::ScrollDown, x, y));
    let scrolled = app.approval().expect("approval").scroll_offset;
    assert!(scrolled > 0, "the wheel moves the expanded argument window");
    assert_eq!(
        app.approval().expect("approval").selected,
        0,
        "the wheel never moves the option cursor"
    );
    let after_down = render_text(&app, 100, 40);
    assert!(
        after_down.contains(&format!("echo item-{scrolled}")),
        "the rendered window starts at the new offset: {after_down}"
    );
    assert!(
        !after_down.contains("echo item-0"),
        "the rows above the window leave the card: {after_down}"
    );
    assert!(
        after_down.contains(&format!("{}1. Yes", detect_glyph_set().picker_cursor())),
        "the focused option is unchanged and still visible: {after_down}"
    );
    assert_ne!(after_down, initial, "the screen moved with the offset");
    handle_mouse(&mut app, mouse(MouseEventKind::ScrollUp, x, y));
    assert!(
        app.approval().expect("approval").scroll_offset < scrolled,
        "the wheel up returns toward the head of the window"
    );
    let before_wheel_end = app.active_scroll().top_offset();
    for _ in 0..12 {
        handle_mouse(&mut app, mouse(MouseEventKind::ScrollDown, x, y));
    }
    let end_offset = app.approval().expect("approval").scroll_offset;
    let at_end = render_text(&app, 100, 40);
    handle_mouse(&mut app, mouse(MouseEventKind::ScrollDown, x, y));
    assert_eq!(
        app.approval().expect("approval").scroll_offset,
        end_offset,
        "the wheel stops at the last page"
    );
    assert_eq!(
        render_text(&app, 100, 40),
        at_end,
        "the last page stays on screen unchanged"
    );
    assert_eq!(
        app.active_scroll().top_offset(),
        before_wheel_end,
        "a wheel at the card's end never scrolls the transcript behind it"
    );
}
