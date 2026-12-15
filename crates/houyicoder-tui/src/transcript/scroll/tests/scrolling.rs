//! Transcript scrolling and search viewport tests.
//!
//! These tests pin top-row anchors, follow-tail behavior, row counts, and
//! search navigation against rendered terminal buffers.

#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::AtomicU32;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use houyicoder_protocol::frontend::SlashCommand;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};
use ratatui::style::Color;

use crate::app::handle_event;
use crate::composition;
use crate::keys::filter::KeyFilter;
use crate::keys::handle_working;
use crate::records::{ToolOutcome, TranscriptLine};
use crate::state::{App, Screen, ViewportMode};
use crate::test_harness::{MockSnapshot, render_buffer, render_text};
use crate::transcript::SequencedFrame;
use crate::transcript::frame::TranscriptFrame;
use houyicoder_protocol::envelope::DurableEventId;
use ratatui::buffer::Buffer;

fn working() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app
}

/// Deliver one agent text frame and rebuild, so the row is one the log can
/// reproduce: a row written onto the transcript alone does not survive the
/// rebuild a later line triggers.
fn agent_row(app: &mut App, text: &str) {
    app.sessions
        .current
        .transcript
        .push_frame(TranscriptFrame::Session(SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text { text: text.into() }),
        )));
    app.rebuild_transcript();
}

/// Deliver one agent text frame the log named, so the row it produces takes
/// the entry's identity: what a session fed by the host actually holds.
fn named_row(app: &mut App, event: &str, text: &str) {
    app.sessions.current.transcript.push_frame(SequencedFrame {
        seq: None,
        event_id: Some(DurableEventId(event.to_string())),
        frame: TranscriptFrame::Session(SessionUpdate::AgentMessageChunk(ContentChunk::new(
            ContentBlock::Text { text: text.into() },
        ))),
    });
    app.rebuild_transcript();
}

fn render(app: &App) -> String {
    render_text(app, 100, 28)
}

#[test]
fn test_scrollback_keeps_top_row() {
    let mut app = working();
    for i in 0..40 {
        app.push_transcript_line(TranscriptLine::System(format!("row-{i}")));
    }
    // A scroll step names the row it lands on from the rows a draw built, and
    // a frame precedes every key in a running terminal.
    drop(render(&app));
    app.park_scroll_at(0);
    let out = render_text(&app, 80, 12);
    let first = out.lines().next().unwrap_or("");
    assert!(
        first.contains("row-0"),
        "first transcript row must remain visible: [{first}]\n{out}"
    );
}

/// Shared /search fixture: a 12-line tool-result body with the query on line 9
/// (mid-body), 60 filler rows after it, and a second match at the tail. This
/// is the search view's actual working condition -- multi-line expanded
/// content with the hit inside the range (not at the line head) and far from
/// the tail. Every search-view test should build on this so it does not
/// regress to single-line short-body minimal cases that hide the multi-row
/// highlight + jump behavior.
fn searchable_transcript() -> Vec<TranscriptLine> {
    let mut body = String::new();
    for i in 0..8 {
        body.push_str(&format!("body line {i}\n"));
    }
    body.push_str("needle mid-body line\n");
    body.push_str("body line 10\n");
    let mut t = vec![TranscriptLine::Tool {
        name: "result".into(),
        tool: "bash".into(),
        status: String::new(),
        invocation: String::new(),
        outcome: ToolOutcome::Success,
        call_id: "c1".into(),
        background_task: None,
        body,
        is_diff: false,
    }];
    for i in 0..60 {
        t.push(TranscriptLine::Agent(format!("filler {i}")));
    }
    t.push(TranscriptLine::Agent("needle again newer".into()));
    t
}

#[test]
fn test_page_up_breaks_follow() {
    let mut app = working();
    for _ in 0..40 {
        app.system_line("a long line of transcript history");
    }
    let out = render(&app);
    println!("--- transcript at tail ---\n{out}\n--- end ---");
    assert!(app.whole_scroll().is_following_tail());
    // Render once so the view publishes cap/total into the Cell fields.
    drop(render(&app));
    app.scroll_transcript_up();
    assert!(
        !app.whole_scroll().is_following_tail(),
        "PgUp should break follow-tail"
    );
    let out = render(&app);
    println!("--- transcript after PgUp ---\n{out}\n--- end ---");
    assert!(
        out.contains("+"),
        "N-more indicator should appear when scrolled back"
    );
    app.scroll_transcript_follow_tail();
    assert!(app.whole_scroll().is_following_tail());
}

/// PgUp then PgDown exercises the down path (which reads the published
/// total via transcript_display_rows, the unified source).
#[test]
fn test_page_down_after_up() {
    let mut app = working();
    for _ in 0..40 {
        app.system_line("a long line of transcript history");
    }
    drop(render(&app));
    app.scroll_transcript_up();
    assert!(!app.whole_scroll().is_following_tail());
    let top_after_up = app.whole_scroll().top_offset();
    app.scroll_transcript_down();
    let top_after_down = app.whole_scroll().top_offset();
    assert!(
        top_after_down >= top_after_up,
        "PgDown must not scroll further up: {top_after_up} -> {top_after_down}"
    );
}

/// An inline expand must leave the visible top where it is: it stops
/// following the tail, and an unpinned fallback offset is 0, which throws the
/// view to the top of the transcript. Both expandable inline blocks (a
/// reasoning summary and a delegation) go through the same pin.
#[test]
fn test_thinking_expand_pins() {
    let mut app = working();
    for _ in 0..40 {
        app.system_line("a long line of transcript history");
    }
    app.push_transcript_line(TranscriptLine::ThoughtFor {
        ms: Some(19_000),
        reasoning: Some("a long train of reasoning".into()),
        tool_summary: None,
        turn_ms: None,
        completed_at_ms: None,
        turn_id: "t1".into(),
    });
    drop(render(&app));
    let top_before = app.whole_scroll().top_offset();
    assert!(
        top_before > 0,
        "the fixture must be taller than the viewport, else the pin is untestable"
    );
    assert!(app.whole_scroll().is_following_tail());
    assert!(app.toggle_thinking_expand(), "the ThoughtFor is expandable");
    assert!(
        !app.whole_scroll().is_following_tail(),
        "expand stops following the tail so the rows below can grow"
    );
    assert_eq!(
        app.whole_scroll().top_offset(),
        top_before,
        "expand must keep the visible top, not fall back to offset 0"
    );
}

#[test]
fn test_subagent_expand_pins() {
    let mut app = working();
    for _ in 0..40 {
        app.system_line("a long line of transcript history");
    }
    app.push_transcript_line(TranscriptLine::Subagent {
        child_sid: "c1".into(),
        subagent_type: "explore".into(),
        summary: "found auth".into(),
        prompt: String::new(),
        folded_transcript: vec![TranscriptLine::Agent("child reply".into())],
        color: None,
    });
    drop(render(&app));
    let top_before = app.whole_scroll().top_offset();
    assert!(top_before > 0, "fixture taller than the viewport");
    assert!(app.toggle_tail_expand(), "the delegation is expandable");
    assert_eq!(
        app.whole_scroll().top_offset(),
        top_before,
        "expand must keep the visible top, not fall back to offset 0"
    );
}

/// The painted input caret hides when the terminal loses focus and returns on
/// refocus while the native cursor remains hidden.
#[test]
fn test_focus_lost_hides_caret() {
    let mut app = working();
    app.ui.input.editor.set("abc".to_string());
    let has_white = |buf: &Buffer| {
        (0..buf.area().height).any(|y| {
            (0..buf.area().width)
                .any(|x| buf.cell((x, y)).unwrap().style().bg == Some(Color::White))
        })
    };
    app.ui.terminal_focused = true;
    let buf = render_buffer(&app, 80, 24);
    assert!(
        has_white(&buf),
        "caret should be inverted (bg White) when focused"
    );
    assert!(
        app.ui.frame.feedback.native_cursor_position.get().is_some(),
        "draw publishes the hidden cursor position for input methods"
    );
    // FocusLost event hides the caret.
    assert!(handle_event(&mut app, Event::FocusLost, &mut KeyFilter::default()).unwrap());
    assert!(
        !app.ui.terminal_focused,
        "FocusLost clears terminal_focused"
    );
    let buf = render_buffer(&app, 80, 24);
    assert!(!has_white(&buf), "no inverted caret when focus lost");
    // FocusGained re-inverts.
    assert!(handle_event(&mut app, Event::FocusGained, &mut KeyFilter::default()).unwrap());
    assert!(app.ui.terminal_focused, "FocusGained sets terminal_focused");
    let buf = render_buffer(&app, 80, 24);
    assert!(has_white(&buf), "caret re-inverted on refocus");
}

/// handle_event dispatches every terminal event variant without panic and
/// reports a change only when the frame can show one. Covers the extracted
/// match arms so the focus-gate extraction does not regress coverage of the
/// moved Key/Mouse/Paste/Resize arms.
#[test]
fn test_handle_event_dispatches_each() {
    let mk = |ev: Event| handle_event(&mut working(), ev, &mut KeyFilter::default()).unwrap();
    assert!(mk(Event::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::NONE
    ))));
    assert!(
        !mk(Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE
        })),
        "pointer motion with nothing dragging changes no frame"
    );
    assert!(mk(Event::Paste("x".into())));
    assert!(mk(Event::Resize(80, 24)));
    assert!(mk(Event::FocusGained));
    assert!(mk(Event::FocusLost));
}

#[test]
fn test_agent_output_no_yank() {
    let mut app = working();
    for _ in 0..40 {
        app.system_line("history line");
    }
    drop(render(&app));
    app.scroll_transcript_up();
    assert!(!app.whole_scroll().is_following_tail());
    app.system_line("fresh line");
    // Agent output (a system line landing at turn end) must NOT yank a user
    // who scrolled back to read history. The scroll state is untouched by a
    // push; re-follow happens only at user action sites (submit, End, etc.).
    assert!(
        !app.whole_scroll().is_following_tail(),
        "agent output yanked a scrolled-up user"
    );
}

fn context_app() -> App {
    let mut app = working();
    app.push_transcript_line(TranscriptLine::User("/context".into()));
    app.run_command(SlashCommand::Context);
    app
}

fn fill_transcript(app: &mut App, n: usize) {
    app.push_transcript_line(TranscriptLine::User("hi".into()));
    app.push_transcript_line(TranscriptLine::Agent("hello back".into()));
    for _ in 0..n {
        app.push_transcript_line(TranscriptLine::System("filler".into()));
    }
}

#[test]
fn test_grid_survives_page_up() {
    let mut app = context_app();
    fill_transcript(&mut app, 20);
    app.ui.navigation.viewport = ViewportMode::Scroll;
    drop(render(&app));
    app.scroll_transcript_up();
    app.scroll_transcript_up();
    let out = render(&app);
    assert!(out.contains("Context Usage"), "header gone: {out}");
    assert!(out.contains("Estimated usage"), "legend gone: {out}");
}

#[test]
fn test_context_grid_visible_top() {
    let mut app = context_app();
    fill_transcript(&mut app, 20);
    app.ui.navigation.viewport = ViewportMode::Scroll;
    drop(render(&app));
    app.park_scroll_at(0);
    let out = render(&app);
    assert!(
        out.contains("Context Usage"),
        "header missing at top: {out}"
    );
    let ue = out.lines().position(|l| l.contains("/context"));
    let gh = out.lines().position(|l| l.contains("Context Usage"));
    assert!(ue.is_some(), "user echo missing: {out}");
    assert!(gh.is_some(), "grid header missing: {out}");
    assert!(ue < gh, "user echo must be above grid header");
}

#[test]
fn test_context_grid_renders_overlap() {
    let mut app = context_app();
    fill_transcript(&mut app, 20);
    app.ui.navigation.viewport = ViewportMode::Scroll;
    drop(render(&app));
    app.park_scroll_at(5);
    let out = render(&app);
    assert!(
        out.contains("Estimated usage") || out.contains("Suggestions"),
        "block tail missing on partial overlap: {out}"
    );
}

#[test]
fn test_context_grid_pgup_working() {
    let mut app = context_app();
    fill_transcript(&mut app, 20);
    app.ui.navigation.viewport = ViewportMode::Working;
    drop(render(&app));
    app.enter_scroll();
    drop(render(&app));
    app.scroll_transcript_up();
    let out = render(&app);
    assert!(
        out.contains("Suggestions")
            || out.contains("Context Usage")
            || out.contains("Estimated usage")
            || out.contains("tokens"),
        "block not visible after PgUp from working: {out}"
    );
}

#[test]
fn test_slash_prefix_needs_boundary() {
    let mut app = working();
    app.ui.input.editor.set("/searchalot".to_string());
    app.submit_input();
    assert!(
        !app.ui.transcript_view.search_active(),
        "/searchalot must not open the search pane"
    );
    assert!(
        app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::User(s) if s == "/searchalot")),
    );

    let mut app = working();
    app.ui.input.editor.set("/rewindfoo".to_string());
    app.submit_input();
    assert!(
        !app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::System(s) if s.contains("unknown stage")),)
    );
}

// /search <query> enters the full-screen verbose search view, scrolled to the
// NEWEST match, and exit clears verbose + in_search + the query + restores
// the viewport. The render assertion pins the user-visible result -- the
// match LINE TEXT is on screen on entry -- not just the internal focus
// variable. Sixty filler lines after the match push it off the tail so the
// assertion discriminates: follow_tail alone leaves the match off-screen and
// reddens; jump_to_focused_match lands on it. The match line text (not the
// query word) is asserted because the query appears in the chrome.
#[test]
fn test_search_opens_newest_match() {
    let mut app = working();
    let mut transcript = vec![TranscriptLine::Agent("needle in history".into())];
    for i in 0..60 {
        transcript.push(TranscriptLine::Agent(format!("filler line {i}")));
    }
    app.sessions.current.transcript = transcript.into();
    // The jump names the row it lands on from the rows a draw built.
    drop(render(&app));
    app.enter_search_view("needle");
    assert!(
        app.ui.transcript_view.search_active(),
        "in_search set on entry"
    );
    assert!(app.ui.verbose, "verbose set on entry");
    assert_eq!(
        app.ui.navigation.viewport,
        ViewportMode::Scroll,
        "enters Scroll mode"
    );
    let matches = app.ui.transcript_view.search_matches();
    assert_eq!(matches.len(), 1, "one needle match");
    assert_eq!(*matches.last().unwrap(), 0, "match is the first line");
    assert_eq!(
        matches[app.ui.transcript_view.search_focus()],
        0,
        "focus = newest (only) match"
    );
    // The match line must be ON SCREEN on entry, not just pointed at. The
    // filler pushes it 60 rows above the tail, so a follow_tail entry leaves
    // it off-screen and this reddens.
    let out = render(&app);
    assert!(
        out.contains("needle in history"),
        "focused match line must be ON SCREEN on entry, not just pointed at:\n{out}"
    );
    app.exit_search_view();
    assert!(
        !app.ui.transcript_view.search_active(),
        "in_search cleared on exit"
    );
    assert!(!app.ui.verbose, "verbose cleared on exit");
    assert_ne!(
        app.ui.navigation.viewport,
        ViewportMode::Scroll,
        "viewport restored on exit"
    );
    assert!(
        app.ui.transcript_view.search_query().is_empty(),
        "query cleared on exit"
    );
}

// The search view renders a SEARCH chrome (the query + match count) and Esc
// exits it, clearing verbose + in_search. Pins the draw_scroll_status SEARCH
// branch + the handle_scroll in_search exit arm.
#[test]
fn test_search_chrome_exit_key() {
    let mut app = working();
    app.sessions.current.transcript = vec![TranscriptLine::Agent("foo here".into())].into();
    app.enter_search_view("foo");
    let out = render(&app);
    assert!(out.contains("SEARCH"), "chrome shows SEARCH: {out}");
    assert!(out.contains("foo"), "query in chrome: {out}");
    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        !app.ui.transcript_view.search_active(),
        "Esc exits the search view"
    );
    assert!(!app.ui.verbose, "Esc clears verbose");
}

// n walks toward the older matches, N toward the newer, and each jump lands
// the focused match on screen. Asserts RENDERED text (the walked-to match
// line), not the focus index -- a focus-only assertion would pass even if the
// screen never scrolled to the match.
#[test]
fn test_n_walks_toward_older() {
    let mut app = working();
    let mut transcript = vec![TranscriptLine::Agent("needle older mention".into())];
    for i in 0..60 {
        transcript.push(TranscriptLine::Agent(format!("filler {i}")));
    }
    transcript.push(TranscriptLine::Agent("needle newer mention".into()));
    app.sessions.current.transcript = transcript.into();
    app.enter_search_view("needle");
    let out = render(&app);
    assert!(
        out.contains("needle newer mention"),
        "entry at newest: {out}"
    );
    // n -> older match; its line text must be ON SCREEN after the jump.
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
    );
    let out = render(&app);
    assert!(
        out.contains("needle older mention"),
        "n walks to the older match on screen: {out}"
    );
    // N -> back to the newer match.
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE),
    );
    let out = render(&app);
    assert!(
        out.contains("needle newer mention"),
        "N walks back to the newer match on screen: {out}"
    );
}

// The focused (current) match carries a yellow background, distinct from the
// Cyan other matches. Asserted at the cell level (the visible highlight), not
// on an internal flag -- a flag-only assertion would pass even if the style
// never reached the screen.
// The focused match carries a yellow background on its query row, even when
// the query sits MID-BODY of a multi-line tool result (the verbose view's
// defining case). Built on searchable_transcript: enter focuses the trailing
// Agent match, then n walks to the older tool result whose query is on body
// line 9. A single-point current_row model marks only the body head and draws
// no yellow on the query row; the range model marks the whole body. Asserted
// at the cell level (visible), mutation-verified by reverting to the single
// point.
#[test]
fn test_search_current_match_yellow() {
    let mut app = working();
    app.sessions.current.transcript = searchable_transcript().into();
    app.enter_search_view("needle");
    // Warm the width (jump reads the width a prior draw measured)
    // then walk to the older, multi-line tool-result match.
    drop(render(&app));
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
    );
    let buf = render_buffer(&app, 80, 24);
    let has_yellow = (0..buf.area().height).any(|y| {
        (0..buf.area().width).any(|x| {
            buf.cell((x, y))
                .map(|c| c.bg == Color::Yellow)
                .unwrap_or(false)
        })
    });
    assert!(
        has_yellow,
        "focused multi-line match must draw yellow on its mid-body query row"
    );
}

// /search --all is recognized but full-history search is not wired into the
// new view: the user is TOLD (not silently degraded -- asking for MORE and
// getting less silently is worse than an error), then the in-memory window
// is searched.
#[test]
fn test_search_all_informs_user() {
    let mut app = working();
    agent_row(&mut app, "needle in window");
    app.run_tui_local_command("search --all needle");
    assert!(
        app.ui.transcript_view.search_active(),
        "--all still enters the search view"
    );
    assert!(app.ui.verbose);
    assert!(
        app.sessions.current.transcript.iter().any(|l| matches!(
            l,
            TranscriptLine::System(s) if s.contains("full-history search is not in the new view yet")
        )),
        "must inform the user full-history is unavailable"
    );
    assert_eq!(
        app.ui.transcript_view.search_matches_len(),
        1,
        "still searches the in-memory window"
    );
}

// The in-view slash re-search bar: pressing slash inside the search view
// opens a 1-row input bar seeded with the current query (less-style:
// slash shows the last pattern, editable). Asserted at the render level:
// the bar's chrome (Enter=re-search hint + the seeded query text) is on
// screen, not just the internal input_mode flag. A flag-only assertion
// would pass even if the bar never rendered.
#[test]
fn test_search_input_opens_seeded() {
    let mut app = working();
    app.sessions.current.transcript = vec![TranscriptLine::Agent("needle match".into())].into();
    app.enter_search_view("needle");
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
    );
    let out = render(&app);
    assert!(
        out.contains("Enter=re-search"),
        "input bar chrome visible: {out}"
    );
    assert!(
        out.contains("needle"),
        "bar seeded with the prior query: {out}"
    );
}

// Committing the in-view bar switches the query and jumps to the NEW
// query's newest match. The discriminating visible assertion is NEGATIVE:
// after commit the OLD query word is gone from the screen entirely (both
// the chrome and the old match line) -- a no-op commit (query unchanged,
// viewport still on the old match) leaves the old word on screen and
// reddens this. Built on a transcript with two distinct queryable terms so
// the switch is observable.
#[test]
fn test_search_commit_switches_query() {
    let mut app = working();
    let mut transcript = vec![TranscriptLine::Agent("needle older".into())];
    for i in 0..60 {
        transcript.push(TranscriptLine::Agent(format!("filler {i}")));
    }
    transcript.push(TranscriptLine::Agent("other newer".into()));
    app.sessions.current.transcript = transcript.into();
    // The jump names the row it lands on from the rows a draw built.
    drop(render(&app));
    app.enter_search_view("needle");
    assert!(render(&app).contains("needle older"));

    // Open the bar, clear the seed, type a new query, commit.
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
    );
    for _ in 0..6 {
        handle_working(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
    }
    for c in "other".chars() {
        handle_working(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    handle_working(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let out = render(&app);
    assert!(
        out.contains("other newer"),
        "new query's newest match on screen: {out}"
    );
    assert!(
        out.contains("n=older"),
        "SEARCH chrome back (bar closed on commit): {out}"
    );
    assert!(
        !out.contains("needle"),
        "old query fully gone (chrome + old match): {out}"
    );
}

// Cancelling the in-view bar (Esc) restores the prior query and matches
// untouched -- the bar never mutated query/matches/focus (snapshot until
// commit), so cancel is a no-op restore. The visible assertion: the SEARCH
// chrome (with n=older suffix, only rendered when the bar is closed) is
// back, and the prior query word is still on screen. If cancel failed to
// close the bar, the input-bar chrome (Enter=re-search) would still show
// and n=older would be absent.
#[test]
fn test_search_cancel_restores_query() {
    let mut app = working();
    app.sessions.current.transcript = vec![TranscriptLine::Agent("needle match".into())].into();
    app.enter_search_view("needle");
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
    );
    // Type junk into the bar -- must NOT affect the committed query.
    for c in "xyz".chars() {
        handle_working(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    handle_working(&mut app, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let out = render(&app);
    assert!(
        out.contains("n=older"),
        "SEARCH chrome restored after cancel (bar closed): {out}"
    );
    assert!(
        out.contains("needle"),
        "prior query still on screen after cancel: {out}"
    );
}

// The in-view bar's cursor-edit keys (Left/Right/Home/End/Delete) and the
// empty-buffer chrome. Each edit is asserted at the render level: the bar
// re-renders the buffer text the edit produced, so a routing miss (a key
// falling to the no-op arm) leaves the prior text and reddens. Ctrl+C
// cancels like Esc (readline convention) -- asserted by the SEARCH chrome
// returning.
#[test]
fn test_search_input_edits_buffer() {
    let mut app = working();
    app.sessions.current.transcript = vec![TranscriptLine::Agent("needle match".into())].into();
    app.enter_search_view("needle");
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
    );
    // Clear the seed to empty -- the empty-buffer hint renders.
    for _ in 0..6 {
        handle_working(
            &mut app,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
    }
    assert!(
        render(&app).contains("(empty"),
        "empty-buffer hint: {}",
        render(&app)
    );
    // Type "abc", then Left + insert X -> "abXc" (Left routes to move_left).
    for c in "abc".chars() {
        handle_working(
            &mut app,
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
        );
    }
    handle_working(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
    );
    assert!(
        render(&app).contains("abXc"),
        "Left+insert: {}",
        render(&app)
    );
    // Home + Delete -> drops the first char -> "bXc" (Home + Delete route).
    handle_working(&mut app, KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    handle_working(&mut app, KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
    assert!(
        render(&app).contains("bXc"),
        "Home+Delete: {}",
        render(&app)
    );
    // End pins the cursor at the tail; Right from End is a no-op (covers
    // End + Right routing); the buffer text is unchanged.
    handle_working(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
    handle_working(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    assert!(
        render(&app).contains("bXc"),
        "End+Right no-op: {}",
        render(&app)
    );
    // Ctrl+C cancels like Esc -- the SEARCH chrome returns.
    handle_working(
        &mut app,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    assert!(
        render(&app).contains("n=older"),
        "Ctrl+C cancels the bar: {}",
        render(&app)
    );
}

// Closing the search view leaves the reader where the jump put them. A
// session's rows are named by the log entries behind them, so the place the
// search view takes has to be a name the transcript view can still resolve
// once that view closes. The draw after the view closes is what starts that
// resolving, and the pass after it is what decides the fate of a place the
// rows cannot hold.
#[test]
fn test_search_exit_keeps_place() {
    let mut app = working();
    named_row(&mut app, "e0", "needle in history");
    for i in 0..40 {
        named_row(
            &mut app,
            &format!("e{}", i + 1),
            &format!("filler line {i}"),
        );
    }
    drop(render(&app));
    app.enter_search_view("needle");
    assert!(
        render(&app).contains("needle in history"),
        "the jump lands on the match"
    );

    app.exit_search_view();
    drop(render(&app));
    app.pump_background_reads();

    let out = render(&app);
    assert!(
        out.contains("needle in history"),
        "the place the jump landed on stands after the search view closes:\n{out}"
    );
}

// A place held by a row the session log never carried cannot be read back from
// it, so the search view gives the place up with a notice rather than holding a
// screen row the corpus does not stand on. The row here was raised by the front
// end alone, which is what a prompt echo is before the host names it.
#[test]
fn test_search_frees_raised_place() {
    let mut app = working();
    for i in 0..40 {
        app.push_transcript_line(TranscriptLine::Agent(format!("raised line {i}")));
    }
    // A step names the row it lands on from the rows a draw built, and a frame
    // precedes every key in a running terminal.
    drop(render(&app));
    app.park_scroll_at(0);
    app.sessions.persistence.snapshot = Some(Arc::new(MockSnapshot {
        lines: vec![TranscriptLine::Agent("only the log holds this".into())],
        log_bytes: 1024,
        truncated: false,
        skipped: 0,
        window_lines: Vec::new(),
        window_start: 0,
        windows: Vec::new(),
        scan_steps: 0,
        scan_calls: AtomicU32::new(0),
    }));

    app.enter_search_view("nothing matches this");
    let out = render(&app);
    assert!(
        out.contains("only the log holds this"),
        "the search view stands on the corpus:\n{out}"
    );
    // The release is decided off the draw path, so it lands on the pass after
    // the one that noticed the row was gone.
    app.pump_background_reads();
    app.exit_search_view();

    let out = render(&app);
    assert!(
        out.contains("scroll position released"),
        "the place the corpus cannot hold is given up where the reader can see it:\n{out}"
    );
}
