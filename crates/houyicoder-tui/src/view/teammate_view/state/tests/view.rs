//! State isolation between the parent transcript and teammate views:
//! the open-row sets and the scroll position belong to the view on screen,
//! a sibling child inherits nothing from the last one, and the parent's
//! full-history search stays gated while a child is on view. The gate
//! covers both directions: the keyboard cannot open a search under a
//! child, and the mouse cannot open a child under a search.

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::agent_message::fleet::FleetEntry;
use crate::app::handle_mouse;
use crate::composition::app;
use crate::keys::handle_ctrl_o;
use crate::records::TranscriptLine;
use crate::state::App;
use crate::state::Screen;
use crate::test_harness::render_text;
use crate::transcript::frame::TranscriptFrame;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};

fn user_frame(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::UserMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

/// A delegation line whose folded child transcript tags every row with the
/// child id, so two children never share row text.
fn subagent_line(sid: &str, rows: usize) -> TranscriptLine {
    TranscriptLine::Subagent {
        child_sid: sid.into(),
        subagent_type: "explore".into(),
        summary: "summary".into(),
        prompt: "task".into(),
        folded_transcript: (0..rows)
            .map(|i| TranscriptLine::Agent(format!("{sid} row {i}")))
            .collect(),
        color: None,
    }
}

/// A working app whose parent transcript holds one user line per frame,
/// followed by two delegation lines with loaded child transcripts.
fn app_with_two_children(parent_rows: usize) -> App {
    let mut app = app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..parent_rows {
        app.sessions
            .current
            .transcript
            .push_frame(user_frame(&format!("parent row {i}")));
    }
    app.rebuild_transcript();
    app.sessions
        .current
        .transcript
        .push(subagent_line("c1", 40));
    app.sessions
        .current
        .transcript
        .push(subagent_line("c2", 40));
    app
}

/// A row opened while one child is on view must not be open when its sibling
/// comes up: the two children are separate views, and the thinking keys
/// are per-log turn counters that repeat across children by construction.
#[test]
fn test_child_expansion_isolation() {
    let mut app = app_with_two_children(5);
    assert!(app.enter_teammate_view_for_sid("c1", false));
    app.ui.transcript_view.toggle_thinking("1".into());
    app.exit_teammate_view();

    assert!(app.enter_teammate_view_for_sid("c2", false));
    assert!(
        app.ui.transcript_view.expanded.thinking.is_empty(),
        "a sibling child starts with its own empty sets, not the last child's keys"
    );
}

/// The parent's open rows are held while a child is on view and reinstalled
/// on the way out: the child must not render the parent's expansion, and
/// the parent must find its expansion exactly as the reader left it.
#[test]
fn test_parent_expansion_survives() {
    let mut app = app_with_two_children(5);
    app.ui.transcript_view.toggle_result("call-p".into());

    assert!(app.enter_teammate_view_for_sid("c1", false));
    assert!(
        !app.ui.transcript_view.expanded.results.contains("call-p"),
        "the child view does not carry the parent's open rows"
    );

    app.exit_teammate_view();
    assert!(
        app.ui.transcript_view.expanded.results.contains("call-p"),
        "the parent's expansion is restored on exit"
    );
}

/// Re-entering a child resumes at the viewport the reader parked: the same
/// rows render, and the scroll is off the tail where the reader left it.
#[test]
fn test_child_scroll_restored() {
    let mut app = app_with_two_children(60);
    assert!(app.enter_teammate_view_for_sid("c1", false));
    // Publish the child totals so the page steps move by a full screen.
    let _first = render_text(&app, 80, 24);
    app.scroll_transcript_up();
    app.scroll_transcript_up();
    let parked = render_text(&app, 80, 24);
    let top = app
        .ui
        .teammate_view
        .as_ref()
        .expect("child on view")
        .scroll
        .top_offset();

    app.exit_teammate_view();
    assert!(app.enter_teammate_view_for_sid("c1", false));
    let view = app.ui.teammate_view.as_ref().expect("child on view");
    assert_eq!(
        view.scroll.top_offset(),
        top,
        "the re-entered child resumes at the parked offset"
    );
    let back = render_text(&app, 80, 24);
    assert_eq!(
        parked, back,
        "the re-entered child renders the parked viewport"
    );
}

/// The full-history search reads the parent session's durable log; opening
/// it while a child is on view would match against the parent and render
/// against the child, and a match jump would move the hidden parent's
/// viewport. The gate refuses the entry, says why, and changes nothing.
#[test]
fn test_child_blocks_search() {
    let mut app = app_with_two_children(60);
    app.park_scroll_at(10);
    let top = app.whole_scroll().top_offset();

    assert!(app.enter_teammate_view_for_sid("c1", false));
    app.enter_search_view("row");

    assert!(
        !app.ui.transcript_view.search_active(),
        "search stays closed while a child is on view"
    );
    assert!(app.ui.teammate_view.is_some(), "the child view stands");
    assert_eq!(
        app.whole_scroll().top_offset(),
        top,
        "the hidden parent's viewport did not move"
    );
    assert!(
        app.ui.notifications.current().is_some(),
        "the refusal is told to the reader, not silent"
    );
}

/// A direct hop from one child to another, the way the fleet pane enters a
/// selected row, passes through the same exit and entry as the gesture
/// path: the second child inherits nothing, the hop exits to the parent's
/// own sets, and the first child's state is parked for its re-entry.
#[test]
fn test_sibling_view_swap() {
    let mut app = app_with_two_children(5);
    app.ui.transcript_view.toggle_result("parent-key".into());

    assert!(app.enter_teammate_view_for_sid("c1", false));
    app.ui.transcript_view.toggle_thinking("a1".into());
    assert!(app.enter_teammate_view_for_sid("c2", false));
    assert_eq!(
        app.ui
            .teammate_view
            .as_ref()
            .expect("child on view")
            .child_sid,
        "c2",
        "the hop lands on the second child"
    );
    assert!(
        app.ui.transcript_view.expanded.thinking.is_empty(),
        "the second child does not inherit the first child's keys"
    );

    app.exit_teammate_view();
    assert!(
        app.ui
            .transcript_view
            .expanded
            .results
            .contains("parent-key"),
        "the hop exits through the parent's own sets"
    );
    assert!(
        !app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"a1".into()),
        "the first child's key does not ride out to the parent"
    );

    assert!(app.enter_teammate_view_for_sid("c1", false));
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"a1".into()),
        "re-entering the first child restores what it had open"
    );
}

/// The expand key acts on the visible view: ctrl+o while a child view is
/// open toggles the child's reasoning row, and the expanded text renders in
/// the view.
#[test]
fn test_ctrl_o_expands_child() {
    let mut app = app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions
        .current
        .transcript
        .push_frame(user_frame("parent row"));
    app.rebuild_transcript();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Subagent {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            summary: "summary".into(),
            prompt: "task".into(),
            folded_transcript: vec![
                TranscriptLine::ThoughtFor {
                    ms: Some(59),
                    reasoning: Some("CHILDTHINK weighing options".into()),
                    tool_summary: None,
                    turn_ms: None,
                    completed_at_ms: None,
                    turn_id: "f3".into(),
                },
                TranscriptLine::Agent("child result".into()),
            ],
            color: None,
        });
    assert!(app.enter_teammate_view_for_sid("c1", false));
    let before = render_text(&app, 100, 30);
    assert!(
        !before.contains("CHILDTHINK"),
        "the row starts collapsed:\n{before}"
    );
    handle_ctrl_o(&mut app);
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"f3".into()),
        "the toggle targets the child row, set: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
    let after = render_text(&app, 100, 30);
    assert!(after.contains("CHILDTHINK"), "the row expands:\n{after}");
}

/// The search gate covers the mouse as well as the keyboard: a click that
/// lands where the fleet strip was drawn before the search opened does not
/// enter a child view. Every frame clears the strip's click target before
/// the screen dispatch, so the router sees an empty rect wherever the
/// search view renders and the keyboard gate cannot be walked around.
#[test]
fn test_search_ignores_fleet_click() {
    let mut app = app_with_two_children(5);
    for sid in ["c1", "c2"] {
        app.sessions
            .current
            .capabilities
            .fleet
            .entries
            .push(FleetEntry {
                agent_id: sid.into(),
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
    let _working = render_text(&app, 80, 24);
    let strip = app.ui.frame.layout.fleet_rect.get();
    assert!(
        strip.width > 0 && strip.height > 0,
        "the strip is a click target while working: {strip:?}"
    );

    app.enter_search_view("row");
    let _search = render_text(&app, 80, 24);
    let cleared = app.ui.frame.layout.fleet_rect.get();
    assert!(
        cleared.width == 0 && cleared.height == 0,
        "the search frame clears the strip's click target: {cleared:?}"
    );

    // Two clicks where the strip stood: the first would select a row and
    // the second would enter its child view, if the old rect still routed.
    for _ in 0..2 {
        handle_mouse(
            &mut app,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: strip.x,
                row: strip.y + 1,
                modifiers: KeyModifiers::NONE,
            },
        );
    }
    assert!(
        app.ui.teammate_view.is_none(),
        "a click on the old strip does not open a child view during search"
    );
    assert!(
        app.ui.transcript_view.search_active(),
        "the search view stands"
    );
}
