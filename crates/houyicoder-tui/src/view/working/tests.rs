use std::sync::{Arc, Mutex};

use houyicoder_platform::desktop::glyphs::detect_glyph_set;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::run::ApprovalRequest;
use ratatui::buffer::CellDiffOption;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::{Terminal, backend::TestBackend};

use crate::agent_message::fleet::FleetEntry;
use crate::agent_message::{ServerEvent, SessionMessage};
use crate::app;
use crate::app::handle_mouse;
use crate::composition;
use crate::fold::{DisplaySlot, compute_fold_groups, display_slots};
use crate::keys;
use crate::pending_prompt::PendingPrompt;
use crate::records::{Approval, ToolOutcome, TranscriptLine};
use crate::selection::RecordingClipboard;
use crate::selection::is_non_selectable;
use crate::selection::{Selection, extract_text};
use crate::state::App;
use crate::state::Pane;
use crate::state::Screen;
use crate::state::ViewportMode;
use crate::test_harness::{render_buffer, render_text};
use crate::todo_view::{TodoStatus, TodoView};
use crate::view::draw;

use super::tail_rows::build_tail_rows;
use ratatui::buffer::Buffer;
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

/// Regression: when an approval card is pending, prior transcript content
/// (a /context grid block and a user "hi" line near the tail) must stay
/// visible, not be erased. The old layout painted the card as a
/// bottom-aligned Clear-over-rect over the transcript area, which wiped the
/// last 13 rows every frame -- so wheel-scrolling up to re-read hi or the
/// grid showed them blanked. The card now occupies a reserved layout region
/// below the transcript, so the transcript keeps its own rows.
#[test]
fn test_approval_keeps_prior_content() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::ContextGrid(composition::context_view()),
        TranscriptLine::User("hi".to_string()),
    ]
    .into();
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".to_string(),
            args: r#"{"command":"ls -la"}"#.to_string(),
            reason: "agent wants to run this tool".to_string(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("hi"),
        "user line must stay visible with approval pending:\n{out}"
    );
    assert!(
        out.contains("Do you want to proceed?"),
        "the approval card must still render in its own region:\n{out}"
    );
}

/// A run raising an approval must show its card wherever the user is
/// looking. A pane drawn full screen hides the transcript the card lives in,
/// so the run sits paused on a verdict and the user, seeing only the pane,
/// waits on a turn that is waiting on them.
#[test]
fn test_approval_folds_focus_view() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Status;
    app.ui.navigation.viewport = ViewportMode::Focus;
    app.raise_agent_approval(approval_ask("c1"), RequestId(1));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Do you want to proceed?"),
        "the card must be on screen after the ask arrives:\n{out}"
    );
}

/// The transcript viewport replaces the working layout too, so an ask raised
/// while the reader is scrolled into the transcript must bring that layout
/// back or the run waits on a verdict nobody can see.
#[test]
fn test_approval_folds_transcript_view() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.viewport = ViewportMode::Scroll;
    app.raise_agent_approval(approval_ask("c1"), RequestId(1));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Do you want to proceed?"),
        "the card must be on screen after the ask arrives:\n{out}"
    );
}

/// The login and review console screens replace the working layout
/// wholesale, and their keys act on the pane rather than the ask. An ask
/// raised while either is up must return to the screen that draws the card,
/// or the run waits on a verdict nobody can see.
#[test]
fn test_approval_returns_to_working() {
    for screen in [Screen::Login, Screen::Console] {
        let mut app = composition::app();
        app.ui.navigation.screen = screen;
        app.raise_agent_approval(approval_ask("c1"), RequestId(1));
        let out = render_text(&app, 80, 24);
        assert!(
            out.contains("Do you want to proceed?"),
            "the card must be on screen after the ask arrives:\n{out}"
        );
    }
}

fn approval_ask(call_id: &str) -> ApprovalRequest {
    ApprovalRequest {
        call_id: call_id.into(),
        tool_name: "bash".into(),
        input: serde_json::json!({"command": "ls"}),
        options: Vec::new(),
        reason: None,
        delegation: None,
    }
}

/// Reasoning folds into the "thought for Ns (ctrl+o)" line
/// BELOW the answer — it does NOT render a separate ✻ thinking row ABOVE the
/// answer. A transcript with a Thinking line (reasoning) followed by an Agent
/// line (answer) must render the answer, and must NOT surface the ✻ thinking
/// row above it. Regression guard: an earlier fix removed the live content
/// echo but left the durable Thinking line rendering above the answer.
#[test]
fn test_thinking_not_above_answer() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".to_string()),
        TranscriptLine::Thinking {
            text: "the user said hi, respond briefly".into(),
        },
        TranscriptLine::Agent("Hi! How can I help?".into()),
    ]
    .into();
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Hi! How can I help?"),
        "answer must render: {out}"
    );
    assert!(
        !out.contains("✻ thinking"),
        "no ✻ thinking row above the answer (folded into thought-for line):\n{out}"
    );
    assert!(
        !out.contains("the user said hi"),
        "reasoning content must not surface above the answer:\n{out}"
    );
}

/// Turn-boundary fold: a completed turn's consecutive tool calls collapse
/// into one dim summary row. Collapsed view shows the summary and hides the
/// individual tool call chips; Ctrl+O and click both toggle expansion.
/// The desync check verifies the count path (fold_aware_rows) matches the
/// render path (draw_transcript rows.len()) in both collapsed and expanded
/// states.
#[test]
#[expect(clippy::too_many_lines, reason = "long by design, kept whole")]
fn test_fold_collapse_expand_toggle() {
    fn tcall(cid: &str, name: &str, brief: &str, oc: ToolOutcome) -> TranscriptLine {
        TranscriptLine::Tool {
            name: name.to_string(),
            tool: name.to_string(),
            status: brief.to_string(),
            invocation: brief.to_string(),
            outcome: oc,
            call_id: cid.to_string(),
            background_task: None,
            body: String::new(),
            is_diff: false,
        }
    }

    fn tresult(cid: &str, body: &str, oc: ToolOutcome) -> TranscriptLine {
        TranscriptLine::Tool {
            name: "result".to_string(),
            tool: "result".to_string(),
            status: String::new(),
            invocation: String::new(),
            outcome: oc,
            call_id: cid.to_string(),
            background_task: None,
            body: body.to_string(),
            is_diff: false,
        }
    }

    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".to_string()),
        tcall("c1", "bash", "ls -la", ToolOutcome::Success),
        tresult("c1", "done", ToolOutcome::Success),
        tcall("c2", "read", "a.rs", ToolOutcome::Success),
        tresult("c2", "content", ToolOutcome::Success),
        TranscriptLine::Agent("all done".into()),
    ]
    .into();

    // --- Collapsed state ---
    let out = render_text(&app, 80, 24);
    let count = app.transcript_display_rows();
    let rendered = app.whole_scroll().total.get();
    assert_eq!(
        count, rendered,
        "desync collapsed: count={count} rendered={rendered}"
    );
    assert!(
        out.contains("Read 1 file"),
        "summary should be present: {out}"
    );
    assert!(
        out.contains("listed 1 directory"),
        "summary should be present: {out}"
    );
    assert!(
        !out.contains("Bash(ls"),
        "collapsed should hide tool calls: {out}"
    );
    assert!(
        !out.contains("Read(a"),
        "collapsed should hide tool calls: {out}"
    );
    assert!(
        out.contains(detect_glyph_set().expand_mark()),
        "collapsed summary offers expand: {out}"
    );
    // Settled collapsed summary indents two spaces without a leading marker,
    // and its preview row shares the two-space gutter used by child results.
    assert!(
        out.contains("  Read 1 file"),
        "completed summary indents two spaces without a gray marker: {out}"
    );
    assert!(
        out.contains(&format!("  {}  ", detect_glyph_set().result_gutter())),
        "hint gutter is aligned: {out}"
    );

    // --- Ctrl+O on summary row expands ---
    let fold_ri = app
        .ui
        .frame
        .keys
        .borrow()
        .fold_keys()
        .iter()
        .position(|k| k.is_some())
        .expect("a fold row should exist");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let fold_y = rect.y + fold_ri as u16;
    let scroll_top = app.whole_scroll().top_offset();
    let _ = fold_y;
    app.ui.selection.transcript.start(0, scroll_top + fold_ri);
    keys::handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    );
    assert!(
        app.ui.transcript_view.expanded.fold_groups.contains("c1#0"),
        "group should be expanded after Ctrl+O"
    );

    let out = render_text(&app, 80, 24);
    let count = app.transcript_display_rows();
    let rendered = app.whole_scroll().total.get();
    assert_eq!(
        count, rendered,
        "desync expanded: count={count} rendered={rendered}"
    );
    assert!(
        out.contains("Bash(ls"),
        "expanded should show tool calls: {out}"
    );
    assert!(
        out.contains("Read(a"),
        "expanded should show tool calls: {out}"
    );
    assert!(
        out.contains("listed 1 directory"),
        "expanded keeps the summary as a collapse-handle header: {out}"
    );
    assert!(
        out.contains(detect_glyph_set().collapse_mark()),
        "expanded summary offers collapse: {out}"
    );
    assert!(
        !out.contains(detect_glyph_set().expand_mark()),
        "expanded summary no longer offers expand: {out}"
    );

    // --- Click on summary row toggles to expanded (same as Ctrl+O) ---
    drop(app.ui.transcript_view.take_expanded());
    render_text(&app, 80, 24);
    let fold_ri = app
        .ui
        .frame
        .keys
        .borrow()
        .fold_keys()
        .iter()
        .position(|k| k.is_some())
        .expect("a fold row should exist");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let fold_y = rect.y + fold_ri as u16;
    app::handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: fold_y,
            modifiers: KeyModifiers::NONE,
        },
    );
    app::handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 0,
            row: fold_y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        app.ui.transcript_view.expanded.fold_groups.contains("c1#0"),
        "click on summary should expand"
    );

    // --- Click on collapse hint toggles back to collapsed ---
    render_text(&app, 80, 24);
    let fold_ri = app
        .ui
        .frame
        .keys
        .borrow()
        .fold_keys()
        .iter()
        .position(|k| k.is_some())
        .expect("a fold row should exist");
    let rect = app.ui.frame.layout.transcript_rect.get();
    let fold_y = rect.y + fold_ri as u16;
    app::handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: fold_y,
            modifiers: KeyModifiers::NONE,
        },
    );
    app::handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 0,
            row: fold_y,
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        !app.ui.transcript_view.expanded.fold_groups.contains("c1#0"),
        "click on collapse hint should collapse"
    );
}

/// Regression for the busy-state count/render gap: the count path
/// (fold_aware_rows) must include the trailing live-preview and spinner rows
/// that draw after the slot region, else count falls below the rendered total
/// while the agent is busy or a reply is streaming. The non-busy desync
/// checks in test_fold_collapse_expand_toggle only cover the slot region.
#[test]
fn test_busy_count_matches_render() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".to_string()),
        TranscriptLine::Agent("working".to_string()),
    ]
    .into();
    // All three trailing blocks active: live reasoning, live assistant, spinner.
    app.start_run_for_test(0);
    {
        let p = app.run_progress_mut().expect("active run");
        p.live_active = true;
        p.live_reasoning_text = "reasoning about the task".into();
        p.live_assistant_text = "partial answer streaming".into();
    }
    let _out = render_text(&app, 80, 24);
    let count = app.transcript_display_rows();
    let rendered = app.whole_scroll().total.get();
    assert_eq!(
        count, rendered,
        "desync busy: count={count} rendered={rendered}"
    );

    // Spinner only (no live text yet): still one trailing row plus spacer.
    {
        let p = app.run_progress_mut().expect("active run");
        p.live_reasoning_text.clear();
        p.live_assistant_text.clear();
    }
    let _out = render_text(&app, 80, 24);
    let count = app.transcript_display_rows();
    let rendered = app.whole_scroll().total.get();
    assert_eq!(
        count, rendered,
        "desync spinner-only: count={count} rendered={rendered}"
    );
}

/// A long live reply renders at the preview's bound, not at the stream's
/// size: the block keeps its head and newest end and names what it released,
/// and the count path and the render path still agree on that bounded text.
#[test]
fn test_long_reply_rows_bounded() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.start_run_for_test(0);
    app.run_progress_mut().expect("active run").live_active = true;
    for _ in 0..40 {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Delta {
            text: "word ".repeat(200),
        }));
    }
    let live = build_tail_rows(Rect::new(0, 0, 80, 24), &app, false);
    let rows = live.text_rows();
    assert!(
        rows.iter().any(|(_, text)| text.contains("chars …")),
        "the live block names what it released, in {} rows",
        rows.len()
    );
    let _out = render_text(&app, 80, 24);
    let count = app.transcript_display_rows();
    let rendered = app.whole_scroll().total.get();
    assert_eq!(
        count, rendered,
        "desync with a released stream: count={count} rendered={rendered}"
    );
    assert!(
        count < 200,
        "40 KB streamed renders at the bound: {count} rows"
    );
}

/// Markdown rendering: assistant text with ##, **, and backticks must
/// appear in the rendered output WITHOUT the raw syntax. The display shows
/// styled text (bold headers, colored code); the copy buffer has clean
/// text. This is the P-B fix: raw markdown is no longer emitted literally.
#[test]
fn test_markdown_strips_syntax() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![TranscriptLine::Agent(
        "## Header\n\nSome **bold** and `code` here.".to_string(),
    )]
    .into();
    let out = render_text(&app, 80, 24);
    assert!(
        !out.contains("##"),
        "heading syntax must be stripped:\n{out}"
    );
    assert!(!out.contains("**"), "bold syntax must be stripped:\n{out}");
    assert!(
        !out.contains("`"),
        "backtick syntax must be stripped:\n{out}"
    );
    assert!(
        out.contains("Header"),
        "heading text must be present:\n{out}"
    );
    assert!(out.contains("bold"), "bold text must be present:\n{out}");
    assert!(out.contains("code"), "code text must be present:\n{out}");
}

/// Full-row copy: the copy buffer (last_all_rows) must contain the FULL
/// transcript, not just the visible slice. When the user selects within
/// the visible area, copy must extract text from the correct rows via
/// scroll-offset mapping. This is the P-A fix: content is no longer lost
/// when the selection extends past the viewport edge.
#[test]
fn test_copy_preserves_scrolled_content() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    // 30 transcript lines; visible area is ~20 rows.
    let lines: Vec<TranscriptLine> = (0..30)
        .map(|i| TranscriptLine::Agent(format!("reply line {i}")))
        .collect();
    app.sessions.current.transcript = lines.into();
    let _out = render_text(&app, 80, 24);
    // last_all_rows should have all 30 lines (plus spacers), not just the
    // ~20 visible ones.
    let all_rows = app.ui.frame.layout.last_all_rows.borrow();
    assert!(
        all_rows.len() > 25,
        "last_all_rows must contain the full transcript, got {} rows",
        all_rows.len()
    );
    // Selection at screen row 0..1 maps to scroll_top + 0..1 in the full
    // rows. Verify the extracted text comes from the scrolled position.
    let rect = app.ui.frame.layout.transcript_rect.get();
    let top = app.whole_scroll().top_offset();
    let mut sel = Selection::default();
    sel.start(0, top);
    sel.update(79, top + 1);
    sel.finish();
    let text = extract_text(&*all_rows, rect, &sel);
    assert!(
        !text.is_empty(),
        "copy must produce text from the full row set"
    );
    assert!(
        text.contains("reply line"),
        "extracted text must contain transcript content, got: {text}"
    );
    let _ = Rect::default();
}

/// Adversarial fold test: two separate fold groups (text breaks them). Click
/// group A's summary to expand it. Group B must stay collapsed — not expand
/// too. Reproduces the user report "click one gray summary, other folded
/// summaries also expand." If the keys are unique per group (first call_id)
/// + the toggle/display are per-key, only A expands.
#[test]
fn test_fold_expand_one_only() {
    fn tcall(cid: &str, name: &str, brief: &str, oc: ToolOutcome) -> TranscriptLine {
        TranscriptLine::Tool {
            name: name.to_string(),
            tool: name.to_string(),
            status: brief.to_string(),
            invocation: brief.to_string(),
            outcome: oc,
            call_id: cid.to_string(),
            background_task: None,
            body: String::new(),
            is_diff: false,
        }
    }
    fn tresult(cid: &str, body: &str, oc: ToolOutcome) -> TranscriptLine {
        TranscriptLine::Tool {
            name: "result".to_string(),
            tool: "result".to_string(),
            status: String::new(),
            invocation: String::new(),
            outcome: oc,
            call_id: cid.to_string(),
            background_task: None,
            body: body.to_string(),
            is_diff: false,
        }
    }

    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".to_string()),
        // Group A: two consecutive bash calls, keyed by c1.
        tcall("c1", "bash", "ls -la", ToolOutcome::Success),
        tresult("c1", "done", ToolOutcome::Success),
        tcall("c2", "bash", "ls -la", ToolOutcome::Success),
        tresult("c2", "done", ToolOutcome::Success),
        TranscriptLine::Agent("middle text".into()), // breaks the group
        // Group B: two more bash calls, keyed by c3.
        tcall("c3", "bash", "find .", ToolOutcome::Success),
        tresult("c3", "done", ToolOutcome::Success),
        tcall("c4", "bash", "find .", ToolOutcome::Success),
        tresult("c4", "done", ToolOutcome::Success),
    ]
    .into();
    render_text(&app, 80, 24);
    // Find the first fold-summary row (group A, key=c1) and click it.
    let rect = app.ui.frame.layout.transcript_rect.get();
    let fold_ri = app
        .ui
        .frame
        .keys
        .borrow()
        .fold_keys()
        .iter()
        .position(|k| k.is_some())
        .expect("a fold row should exist");
    assert_eq!(
        app.ui.frame.keys.borrow().fold_keys()[fold_ri].as_deref(),
        Some("c1#0"),
        "first fold row should be group A (key c1#0)"
    );
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y + fold_ri as u16,
            modifiers: KeyModifiers::NONE,
        },
    );
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: rect.x,
            row: rect.y + fold_ri as u16,
            modifiers: KeyModifiers::NONE,
        },
    );
    // Only c1 expanded, not c3.
    assert!(
        app.ui.transcript_view.expanded.fold_groups.contains("c1#0"),
        "c1 expanded"
    );
    assert!(
        !app.ui.transcript_view.expanded.fold_groups.contains("c3"),
        "c3 must NOT expand when c1 is clicked: {:?}",
        app.ui.transcript_view.expanded.fold_groups
    );
    // Render: group A's calls visible (the ⏺ Bash(ls -la) chip expands),
    // group B's calls hidden — collapsed shows only the summary + ⎿ $find .
    // hint preview, NOT the ⏺ Bash(find .) chip. The hint intentionally
    // reveals the last command (that's its job), so distinguish collapsed
    // from expanded by the chip glyph, not the bare command substring.
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Bash(ls -la)"),
        "group A expanded shows its chip: {out}"
    );
    assert!(
        !out.contains("Bash(find .)"),
        "group B collapsed hides its chip (hint ⎿ $find . is ok): {out}"
    );
}

/// Selection anchor stays in content-row space, not on border rows or blank
/// tail rows. The rect can include blank rows below the content tail and can
/// be one frame stale. The Down handler clamps the click to the last visible
/// content row, and the overlay skips rows beyond the visible content.
/// Verifies: (1) anchor content row maps to a real row, (2) drag past the
/// bottom edge keeps the focus on a content row, (3) overlay never paints on
/// the border row or blank tail rows.
#[test]
#[expect(clippy::too_many_lines, reason = "long by design, kept whole")]
fn test_anchor_clamped_to_content() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::User("alpha bravo charlie".into()),
        TranscriptLine::Agent("delta echo foxtrot".into()),
    ]
    .into();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    app.ui.clipboard = Arc::new(RecordingClipboard {
        captured: captured.clone(),
    });
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.transcript_rect.get();
    assert!(rect.height > 1, "transcript rect must have height");
    let bottom = rect.y + rect.height - 1;
    let border_y = rect.y + rect.height;
    let total = app.whole_scroll().total.get();
    let scroll_top = app.whole_scroll().top_offset();
    let visible = total.saturating_sub(scroll_top).min(rect.height as usize);
    assert!(
        visible < rect.height as usize,
        "test needs content that does NOT fill the viewport (visible={} < height={})",
        visible,
        rect.height
    );
    let last_content_y = rect.y + visible as u16 - 1;

    // Click at the very bottom of the transcript rect — a blank tail row.
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: bottom,
            modifiers: KeyModifiers::NONE,
        },
    );
    // Anchor must be clamped to the last content row, not the blank tail.
    let (_, acr) = app
        .ui
        .selection
        .transcript
        .anchor
        .expect("anchor set after click");
    let last_content_row = scroll_top + (last_content_y as usize) - rect.y as usize;
    assert_eq!(
        acr, last_content_row,
        "anchor must be clamped to the last content row, not the blank tail"
    );
    assert!(
        acr < app.ui.frame.layout.last_all_rows.borrow().len(),
        "anchor content row {acr} must index a real row in last_all_rows (len={})",
        app.ui.frame.layout.last_all_rows.borrow().len()
    );

    // Drag past the bottom edge into the input border area.
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: rect.x + 40,
            row: border_y,
            modifiers: KeyModifiers::NONE,
        },
    );
    let (_, fcr) = app
        .ui
        .selection
        .transcript
        .focus
        .expect("focus set after drag");
    assert!(
        fcr <= last_content_row,
        "focus row {fcr} must be clamped to the last content row {last_content_row}"
    );

    // Release auto-copies (direct paste works); the selection was clamped to
    // content rows, not blank tail rows.
    handle_mouse(
        &mut app,
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: rect.x + 40,
            row: border_y,
            modifiers: KeyModifiers::NONE,
        },
    );

    // The copied text must be real content (the selection was clamped to
    // content rows, not blank tail rows).
    let got = captured.lock().expect("captured").clone();
    assert_eq!(got.len(), 1, "one copy on mouse-up: {got:?}");
    assert!(
        got[0].contains("alpha")
            || got[0].contains("bravo")
            || got[0].contains("charlie")
            || got[0].contains("delta")
            || got[0].contains("echo")
            || got[0].contains("foxtrot"),
        "copied text must be transcript content, got: {got:?}"
    );

    // Render with a selection spanning into the blank tail and verify the
    // overlay never paints on border or blank-tail rows.
    app.ui.selection.transcript.start(rect.x, last_content_row);
    app.ui.selection.transcript.update(
        rect.x + 10,
        scroll_top + (bottom as usize) - rect.y as usize,
    );
    app.ui.selection.transcript.finish();
    let buf = render_buffer(&app, 80, 24);
    // Border row must have no selection bg.
    if border_y < 24 {
        for x in 0..80 {
            let cell = buf.cell((x, border_y)).expect("border cell");
            assert!(
                cell.bg == Color::Reset,
                "overlay must not paint on border row {border_y} col {x}: bg {:?}",
                cell.bg
            );
        }
    }
    // Blank tail rows (between content and border) must have no selection bg.
    if visible < rect.height as usize {
        for y in (last_content_y + 1)..border_y {
            for x in rect.x..rect.x + rect.width.min(10) {
                let cell = buf.cell((x, y)).expect("tail cell");
                assert!(
                    cell.bg == Color::Reset,
                    "overlay must not paint on blank tail row {y} col {x}: bg {:?}",
                    cell.bg
                );
            }
        }
    }
}

/// The checklist renders inline at the transcript tail, so the count path
/// (fold_aware_rows, via live_trailing_row_count) must include its rows plus
/// the leading spacer and match the rendered total in the collapsed, expanded,
/// and all-done states — otherwise the scroll offset drifts past real rows.
#[test]
fn test_todo_count_matches_render() {
    fn item(content: &str, status: TodoStatus) -> TodoView {
        let active_form = (status == TodoStatus::InProgress).then(|| format!("doing {content}"));
        TodoView {
            content: content.into(),
            status,
            active_form,
        }
    }

    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![TranscriptLine::User("go".to_string())].into();
    app.sessions.current.todos.items = vec![
        item("a", TodoStatus::Completed),
        item("b", TodoStatus::InProgress),
        item("c", TodoStatus::Pending),
        item("d", TodoStatus::Pending),
    ];

    // Collapsed: two visible items plus a hidden-count footer.
    let _out = render_text(&app, 80, 24);
    assert_eq!(
        app.transcript_display_rows(),
        app.whole_scroll().total.get(),
        "desync collapsed checklist"
    );

    // Expanded: every item renders.
    app.sessions.current.todos.expanded = true;
    let _out = render_text(&app, 80, 24);
    assert_eq!(
        app.transcript_display_rows(),
        app.whole_scroll().total.get(),
        "desync expanded checklist"
    );

    // All done: a single summary line.
    app.sessions.current.todos.expanded = false;
    app.sessions.current.todos.items = vec![
        item("a", TodoStatus::Completed),
        item("b", TodoStatus::Completed),
    ];
    let _out = render_text(&app, 80, 24);
    assert_eq!(
        app.transcript_display_rows(),
        app.whole_scroll().total.get(),
        "desync all-done checklist"
    );
}

/// The checklist items are selectable transcript rows: the row set the
/// selection/copy path reads carries the glyph-plus-label text as plain
/// content (no non-selectable widget tag), so a drag can copy the checklist.
#[test]
fn test_todo_rows_are_selectable() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.start_run_for_test(1);
    app.sessions.current.transcript = vec![TranscriptLine::User("go".to_string())].into();
    app.sessions.current.todos.items = vec![
        TodoView {
            content: "write code".into(),
            status: TodoStatus::InProgress,
            active_form: Some("writing code".into()),
        },
        TodoView {
            content: "ship it".into(),
            status: TodoStatus::Pending,
            active_form: None,
        },
    ];
    let _out = render_text(&app, 80, 24);
    let rows = app.ui.frame.layout.last_all_rows.borrow();
    let todo_rows: Vec<&(u8, String)> = rows
        .iter()
        .filter(|(_, s)| s.contains("writing code") || s.contains("ship it"))
        .collect();
    assert!(
        todo_rows.len() >= 2,
        "checklist items must appear in the selectable row set: {rows:?}"
    );
    for (tag, text) in todo_rows {
        assert!(
            !is_non_selectable(*tag),
            "checklist row must be selectable, got tag {tag} for {text:?}"
        );
    }
}

/// A long checklist item that exceeds the terminal width is truncated with an
/// ellipsis instead of running past the boundary.
#[test]
fn test_todo_item_truncation() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![TranscriptLine::User("go".to_string())].into();
    let long_desc = "C1 + C2 + C3a(7f5dc8a62) + C3b#3(32118fa98) + C3b#4(e6d980aa0) + C3b#5 credential_access validator";
    app.sessions.current.todos.items = vec![TodoView {
        content: long_desc.into(),
        status: TodoStatus::Completed,
        active_form: None,
    }];
    let width = 60;
    let out = render_text(&app, width, 24);
    let row = out
        .lines()
        .find(|l| l.contains('✔'))
        .expect("completed item rendered");
    assert!(
        row.contains(detect_glyph_set().ellipsis()),
        "long item must be truncated with an ellipsis: {row}"
    );
    assert!(
        !row.contains("credential_access"),
        "the tail of the long item must be cut off: {row}"
    );
}

/// Eager tool callers reuse one call_id across distinct calls. Two groups
/// sharing a call_id must get distinct expanded-set keys (call_id#ordinal) so
/// expanding one does not expand the other — a bare call_id collides on the
/// HashSet.
#[test]
fn test_distinct_keys_callid_reuse() {
    fn tcall(cid: &str, brief: &str, oc: ToolOutcome) -> TranscriptLine {
        TranscriptLine::Tool {
            name: "bash".to_string(),
            tool: "bash".to_string(),
            status: brief.to_string(),
            invocation: brief.to_string(),
            outcome: oc,
            call_id: cid.to_string(),
            background_task: None,
            body: String::new(),
            is_diff: false,
        }
    }
    fn tresult(cid: &str, oc: ToolOutcome) -> TranscriptLine {
        TranscriptLine::Tool {
            name: "result".to_string(),
            tool: "result".to_string(),
            status: String::new(),
            invocation: String::new(),
            outcome: oc,
            call_id: cid.to_string(),
            background_task: None,
            body: String::new(),
            is_diff: false,
        }
    }
    let t = vec![
        TranscriptLine::User("turn one".into()),
        tcall("c1", "ls", ToolOutcome::Success),
        tresult("c1", ToolOutcome::Success),
        TranscriptLine::Agent("mid".into()),
        // Same call_id c1, reused by an eager caller in turn two.
        tcall("c1", "find .", ToolOutcome::Success),
        tresult("c1", ToolOutcome::Success),
    ];
    let groups = compute_fold_groups(&t, false);
    assert_eq!(groups.len(), 2, "two groups (Agent line breaks the run)");
    assert_ne!(groups[0].key, groups[1].key, "same call_id, distinct keys");
    assert_eq!(groups[0].key, "c1#0");
    assert_eq!(groups[1].key, "c1#1");
    // Expanding only the first group leaves the second collapsed.
    let mut expanded = HashSet::new();
    expanded.insert(groups[0].key.clone());
    let slots = display_slots(&t, &groups, &expanded, false);
    let summaries: Vec<_> = slots
        .iter()
        .filter(|s| matches!(s, DisplaySlot::Summary(_)))
        .collect();
    assert_eq!(
        summaries.len(),
        2,
        "both summaries render (group 1 header, group 2 collapsed)"
    );
}

/// A collapsed delegation head is dim, like every other collapse handle in
/// the transcript. It was the one expandable row rendered as ordinary
/// content, so it read as a message that happened to mention a keybinding.
/// The agent type keeps its badge color so parallel delegations stay
/// distinguishable.
#[test]
fn test_subagent_head_dim() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Subagent {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            summary: "found auth".into(),
            prompt: String::new(),
            folded_transcript: Vec::new(),
            color: None,
        });
    let buf = render_buffer(&app, 80, 24);
    let handle = buf
        .content()
        .iter()
        .find(|c| c.symbol() == detect_glyph_set().result_gutter())
        .expect("the delegation handle glyph renders");
    assert_eq!(
        handle.style().fg,
        Some(Color::DarkGray),
        "the collapsed head is dim"
    );
}

/// Inside an expanded delegation the child rows are shown, not operated: no
/// row advertises its own expand, and none publishes a toggle handle. The
/// enclosing block is the one thing the next Ctrl+O or click acts on, so the
/// user cannot end up toggling a block nested inside the one they opened.
#[test]
fn test_child_rows_hide_handles() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Subagent {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            summary: "found auth".into(),
            prompt: String::new(),
            folded_transcript: vec![
                TranscriptLine::ThoughtFor {
                    ms: Some(4_000),
                    reasoning: Some("child reasoning".into()),
                    turn_ms: None,
                    completed_at_ms: None,
                    turn_id: "child-turn".into(),
                },
                TranscriptLine::Agent("child answer".into()),
            ],
            color: None,
        });
    app.ui.transcript_view.toggle_subagent("c1".into());
    let out = render_text(&app, 80, 24);
    assert!(out.contains("child answer"), "child rows render: {out}");
    assert_eq!(
        out.lines()
            .filter(|line| line
                .trim_end()
                .ends_with(detect_glyph_set().collapse_mark()))
            .count(),
        1,
        "only the delegation head advertises a toggle: {out}"
    );
    assert!(
        app.ui
            .frame
            .keys
            .borrow()
            .turn_ids()
            .iter()
            .all(|t| t.is_none()),
        "no child row publishes a reasoning handle: {:?}",
        app.ui.frame.keys.borrow().turn_ids()
    );
}

/// An expanded delegation shades its whole block, head included, the way an
/// expanded tool fold group does. Without it the same gesture produced two
/// different results and the block's extent was invisible — a reader could
/// not tell where the child's output ended, which is how an expanded
/// delegation came to look like the transcript repeating itself.
#[test]
fn test_expanded_subagent_shaded() {
    let shade = Color::Indexed(238);
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Subagent {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            summary: "found auth".into(),
            prompt: String::new(),
            folded_transcript: vec![TranscriptLine::Agent("child answer".into())],
            color: None,
        });
    // Collapsed: the head is ordinary transcript, no block background.
    let buf = render_buffer(&app, 80, 24);
    let head_bg = |buf: &Buffer| {
        buf.content()
            .iter()
            .find(|c| c.symbol() == detect_glyph_set().result_gutter())
            .expect("the delegation handle glyph renders")
            .style()
            .bg
    };
    assert_ne!(head_bg(&buf), Some(shade), "collapsed head is not shaded");
    app.ui.transcript_view.toggle_subagent("c1".into());
    let buf = render_buffer(&app, 80, 24);
    assert_eq!(
        head_bg(&buf),
        Some(shade),
        "expanded head joins the shaded block"
    );
    // A child row inside the block is shaded too: find the row carrying the
    // child's answer and read a cell from it.
    let width = buf.area().width;
    let child_row = (0..buf.area().height)
        .find(|y| {
            (0..width)
                .map(|x| {
                    buf.cell((x, *y))
                        .map_or(" ".to_string(), |c| c.symbol().to_string())
                })
                .collect::<String>()
                .contains("child answer")
        })
        .expect("the child row renders");
    let cell = buf.cell((1, child_row)).expect("a cell on the child row");
    assert_eq!(
        cell.style().bg,
        Some(shade),
        "child rows are shaded as part of the block"
    );
}

/// An expanded reasoning block and an expanded tool result shade their own
/// rows the way an expanded fold group does, so the reader sees the block's
/// extent before a click collapses it.
#[test]
fn test_expanded_thought_result_shade() {
    let shade = Color::Indexed(238);
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let long_body = (0..20)
        .map(|i| format!("alpha output line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    app.sessions.current.transcript = vec![
        TranscriptLine::User("go".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(4_000),
            reasoning: Some("first reasoning line\nsecond reasoning line".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
        TranscriptLine::Tool {
            name: "edit".into(),
            tool: "edit".into(),
            status: "probe".into(),
            invocation: "probe".into(),
            outcome: ToolOutcome::Success,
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
            outcome: ToolOutcome::Success,
            call_id: "c1".into(),
            background_task: None,
            body: long_body,
            is_diff: false,
        },
    ]
    .into();
    app.ui.transcript_view.toggle_thinking("t1".into());
    app.ui.transcript_view.toggle_result("c1".into());
    app.bump_transcript_version();
    let buf = render_buffer(&app, 80, 40);
    let row_bg = |needle: &str| -> Option<Color> {
        let width = buf.area().width;
        (0..buf.area().height).find_map(|y| {
            let text: String = (0..width)
                .map(|x| {
                    buf.cell((x, y))
                        .map_or(" ".to_string(), |c| c.symbol().to_string())
                })
                .collect();
            if text.contains(needle) {
                buf.cell((1, y)).expect("cell").style().bg
            } else {
                None
            }
        })
    };
    assert_eq!(
        row_bg("first reasoning line"),
        Some(shade),
        "expanded reasoning rows are shaded"
    );
    assert_eq!(
        row_bg("alpha output line 03"),
        Some(shade),
        "expanded result rows are shaded"
    );
}

/// Clicking the fleet strip selects the row under the pointer, and a second
/// click on the selected row drills into that child. The strip was the one
/// clickable-looking surface with no click target at all, which read as the
/// selection not existing.
#[test]
fn test_fleet_click_selects() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..2 {
        app.sessions
            .current
            .capabilities
            .fleet
            .entries
            .push(FleetEntry {
                agent_id: format!("c{i}"),
                subagent_type: "explore".into(),
                description: String::new(),
                turn: 1,
                tokens: 10,
                tool_uses: 0,
                last_activity: None,
                outcome: None,
                completed_at: None,
                started_at: None,
                backend: None,
                foreground: false,
            });
    }
    drop(render_text(&app, 80, 24));
    let rect = app.ui.frame.layout.fleet_rect.get();
    assert!(rect.height >= 2, "the strip is drawn: {rect:?}");
    let click = |app: &mut App, y: u16| {
        handle_mouse(
            app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rect.x,
                row: y,
                modifiers: KeyModifiers::NONE,
            },
        );
    };
    click(&mut app, rect.y + 1);
    assert_eq!(
        app.ui.fleet.selected(),
        Some(1),
        "first click selects the row"
    );
    assert!(
        app.ui.teammate_view.is_none(),
        "one click does not drill in"
    );
}

/// A user message renders as one complete background band, including padding
/// after CJK text, so the row remains distinct without isolated gray cells.
#[test]
fn test_user_background_band() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript =
        vec![TranscriptLine::User("中途插话到底有没有问题".into())].into();
    let buf = render_buffer(&app, 31, 12);
    let area = app.ui.frame.layout.transcript_rect.get();
    let user_y = (area.y..area.y + area.height)
        .find(|y| {
            buf.cell((area.x, *y))
                .is_some_and(|cell| cell.symbol() == ">")
        })
        .expect("user row");

    let missing: Vec<_> = (area.x..area.x + area.width - 1)
        .filter(|x| {
            let continuation = *x > area.x
                && buf
                    .cell((*x - 1, user_y))
                    .is_some_and(|cell| UnicodeWidthStr::width(cell.symbol()) > 1);
            !continuation
                && buf
                    .cell((*x, user_y))
                    .is_none_or(|cell| cell.style().bg != Some(Color::Indexed(238)))
        })
        .collect();
    assert!(missing.is_empty(), "background gaps at columns {missing:?}");
    let first_wide = buf.cell((area.x + 2, user_y)).expect("first CJK cell");
    assert_eq!(first_wide.diff_option, CellDiffOption::AlwaysUpdate);
    let continuation = buf.cell((area.x + 3, user_y)).expect("continuation cell");
    assert_eq!(continuation.diff_option, CellDiffOption::None);
    let row_tail = buf
        .cell((area.x + area.width - 1, user_y))
        .expect("row tail");
    assert_eq!(
        row_tail.style().bg,
        Some(Color::Reset),
        "rightmost edge stays at default background so terminal margins do not tint"
    );
    assert_eq!(row_tail.diff_option, CellDiffOption::AlwaysUpdate);
}

/// Removing a user row clears its background on the next terminal frame.
#[test]
fn test_user_background_clears() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![TranscriptLine::User("中途插话".into())].into();
    let mut terminal = Terminal::new(TestBackend::new(31, 12)).expect("terminal");
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("first draw");
    let area = app.ui.frame.layout.transcript_rect.get();
    let user_y = (area.y..area.y + area.height)
        .find(|y| {
            terminal
                .backend()
                .buffer()
                .cell((area.x, *y))
                .is_some_and(|cell| cell.symbol() == ">")
        })
        .expect("user row");

    app.sessions.current.transcript = vec![TranscriptLine::Agent("replacement".into())].into();
    app.bump_transcript_version();
    terminal
        .draw(|frame| draw(frame, &app))
        .expect("second draw");

    assert!((area.x..area.x + area.width).all(|x| {
        terminal
            .backend()
            .buffer()
            .cell((x, user_y))
            .is_some_and(|cell| cell.style().bg != Some(Color::Indexed(238)))
    }));
}

/// A turn whose recorded duration is under a second draws in milliseconds.
/// The builder's text is the whole contract here, so the row is asserted
/// through a real draw of the working surface rather than at the builder
/// alone: a sub-second turn must not claim it took no time.
#[test]
fn test_thought_row_subsecond_draw() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.transcript = vec![
        TranscriptLine::Agent("done".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(620),
            reasoning: Some("a turn that ran under a second".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
    ]
    .into();

    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Thought for 620ms"),
        "a sub-second turn draws in milliseconds:\n{out}"
    );
    assert!(
        !out.contains("Thought for 0s"),
        "the row must not claim the turn took no time:\n{out}"
    );
}

mod delegation_head;

mod bash_progress;

mod highlight;

mod recap;

mod shell_row;
