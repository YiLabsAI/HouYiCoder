//! Reading the scrollback: the rows above the viewport, the messages that land
//! while the reader is scrolled back, the label that offers a return to the
//! tail, and the wheel that moves the viewport. Each test states the
//! invariant it pins.

use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{
    ContentChunk, SessionUpdate, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};
use unicode_width::UnicodeWidthStr;

use super::super::user_row;
use crate::agent_message::{ServerEvent, SessionMessage};
use crate::app::handle_mouse;
use crate::composition;
use crate::records::TranscriptLine;
use crate::scroll::VIEWABLE_SCROLLBACK_CAP;
use crate::state::{App, EventCursor, Screen};
use crate::test_harness::{render_buffer, render_text};
use crate::transcript::frame::{FrontendRow, TranscriptFrame};

fn agent_msg(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::AgentMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

/// A tool-only frame (no adjacent agent text) — must not tick the message count.
fn tool_call_frame(id: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::ToolCall(
        ToolCall::new(id, "grep").status(ToolCallStatus::InProgress),
    ))
}

/// A tool result frame: the call finished and its output arrived.
fn tool_result_frame(id: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
        id,
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .raw_output(serde_json::json!({ "output": "ok" })),
    )))
}

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

/// Fill the transcript with more than one viewport of system lines, render,
/// scroll back one line-step, and re-render so the label rect is published.
fn app_scrolled_back() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..50 {
        app.system_line(format!("history line {i:02}"));
    }
    let _out = render_text(&app, 80, 24);
    app.scroll_transcript_line_up(3);
    let _out = render_text(&app, 80, 24);
    app
}

/// The label sits at the transcript's true center, not at a guessed offset
/// that would read as off-center in every ordinary scrollback.
#[test]
fn test_label_sits_at_center() {
    let app = app_scrolled_back();
    let _out = render_text(&app, 80, 24);
    let t = app.ui.frame.layout.transcript_rect.get();
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    let centered = t.x + t.width.saturating_sub(rect.width) / 2;
    assert_eq!(
        rect.x, centered,
        "the label centers in the transcript: label={rect:?} transcript={t:?}"
    );
}

/// Returning to the tail leaves no click target behind: the hit rectangle
/// zeroes so a later click lands on the transcript surface.
#[test]
fn test_label_rect_clears() {
    let mut app = app_scrolled_back();
    let _out = render_text(&app, 80, 24);
    assert!(
        app.ui.frame.layout.jump_to_bottom_rect.get().width > 0,
        "the label shows while scrolled back"
    );
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    handle_mouse(
        &mut app,
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            rect.x + rect.width / 2,
            rect.y,
        ),
    );
    let _out = render_text(&app, 80, 24);
    assert_eq!(
        app.ui.frame.layout.jump_to_bottom_rect.get(),
        Rect::new(0, 0, 0, 0),
        "a hidden label keeps no hit rectangle"
    );
}

/// Agent text arriving while scrolled back counts once per visible message.
/// A tool call does not split the reply above it: the call and the text
/// introducing it are one reply to the reader. Driven through the production
/// path (handle_agent_message), not a hand-built frame Vec.
#[test]
fn test_agent_count_rises() {
    let mut app = app_scrolled_back();
    assert_eq!(app.new_message_count().count, 0, "no new agent content yet");
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("first response").into(),
    )));
    assert_eq!(
        app.new_message_count().count,
        1,
        "one agent message since snapshot"
    );
    // A tool call within the same reply does NOT start a new count.
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        tool_call_frame("c1").into(),
    )));
    assert_eq!(
        app.new_message_count().count,
        1,
        "tool call within a reply does not split the count"
    );
    // More agent text after the call, before its result, is still the
    // reply that introduced the call — still 1.
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("continuing").into(),
    )));
    assert_eq!(
        app.new_message_count().count,
        1,
        "text between a call and its result belongs to the same reply"
    );
}

/// The reply that answers a tool result is a message of its own: a reply that
/// searches, reads, and then answers lands as several messages, and the label
/// states that number. A tool call alone does not split the reply above it,
/// and a chunk carrying no text neither counts nor ends that reply.
#[test]
fn test_count_rises_per_reply() {
    let mut app = app_scrolled_back();
    for frame in [
        agent_msg("searching"),
        agent_msg("   "),
        tool_call_frame("c1"),
        agent_msg("reading"),
    ] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert_eq!(
        app.new_message_count().count,
        1,
        "one reply, with its call and a blank chunk, is still one message"
    );
    for frame in [tool_result_frame("c1"), agent_msg("answering")] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert_eq!(
        app.new_message_count().count,
        2,
        "text reasoning about a result is a new message"
    );
    // The user speaking ends the reply above it: the next agent text answers
    // a new prompt and is a message of its own.
    for frame in [user_msg("next question"), agent_msg("reply")] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert_eq!(
        app.new_message_count().count,
        3,
        "the reply to a new prompt counts as a new message"
    );
    // A chunk that paints nothing must not count where a reply would begin:
    // the label would otherwise claim a message the reader cannot see.
    for frame in [tool_result_frame("c2"), agent_msg("\n")] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert_eq!(
        app.new_message_count().count,
        3,
        "a chunk with no visible text does not count as a message"
    );
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("3 new messages"),
        "the label states the count:\n{out}"
    );
}

/// The label states at most 99. Past that the exact number stops informing
/// the reader, so the count reads 99+ instead of growing without bound.
#[test]
fn test_count_caps_label() {
    let mut app = app_scrolled_back();
    for i in 0..120 {
        let call = format!("c{i}");
        for frame in [
            agent_msg(&format!("reply {i}")),
            tool_call_frame(&call),
            tool_result_frame(&call),
        ] {
            app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
        }
    }
    assert_eq!(app.new_message_count().count, 120, "every reply counts");
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("99+ new messages"),
        "the label caps the stated count:\n{out}"
    );
}

/// The cap is a boundary, not a saturation point: at exactly the cap the
/// label states the true count, and the at-least marker appears only once
/// one more message lands. A reader must never see "99+" for 99 messages.
#[test]
fn test_label_cap_boundary() {
    let mut app = app_scrolled_back();
    for i in 0..99 {
        let call = format!("c{i}");
        for frame in [
            agent_msg(&format!("reply {i}")),
            tool_call_frame(&call),
            tool_result_frame(&call),
        ] {
            app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
        }
    }
    assert_eq!(app.new_message_count().count, 99);
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("99 new messages"),
        "the label states the exact count at the cap:\n{out}"
    );
    assert!(
        !out.contains("99+ new messages"),
        "no at-least marker while the count is exactly the cap:\n{out}"
    );
    for frame in [
        agent_msg("reply 99"),
        tool_call_frame("c99"),
        tool_result_frame("c99"),
    ] {
        app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
    }
    assert_eq!(app.new_message_count().count, 100);
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("99+ new messages"),
        "one past the cap reads as a floor:\n{out}"
    );
}

/// A narrow viewport must clip the label to the transcript's width instead of
/// overflowing it, and a click on what is left still returns to the tail.
#[test]
fn test_label_fits_narrow_width() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..50 {
        app.system_line(format!("history line {i:02}"));
    }
    let _out = render_text(&app, 16, 24);
    app.scroll_transcript_line_up(3);
    let out = render_text(&app, 16, 24);
    let t = app.ui.frame.layout.transcript_rect.get();
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    assert_eq!(rect.height, 1, "the label keeps its row at 16 columns");
    assert!(
        rect.width <= t.width && rect.x >= t.x && rect.x + rect.width <= t.x + t.width,
        "the label must stay inside the transcript: label={rect:?} transcript={t:?}"
    );
    assert!(
        out.contains("Jump to bottom"),
        "the label still names its action when clipped:\n{out}"
    );
    let px = rect.x + rect.width / 2;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), px, rect.y),
    );
    assert!(
        app.whole_scroll().is_following_tail(),
        "the clipped label keeps its click target"
    );
}

/// The viewable window drops its oldest rows once it passes the cap. A
/// transcript-length baseline would saturate the count to zero after that
/// drop; the frame-index baseline survives, because frames truncate only on
/// rewind. Trim runs only at the tail, so the cap holds on resume, not
/// mid-scroll-back: the count is frame-based and tracks frames, not the
/// transcript length that changes while scrolled away.
#[test]
fn test_evicted_keeps_count() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..VIEWABLE_SCROLLBACK_CAP + 1 {
        app.sessions
            .current
            .transcript
            .push_frame(TranscriptFrame::Frontend(FrontendRow::Echo(format!(
                "filler line {i}"
            ))));
    }
    app.rebuild_transcript();
    assert_eq!(
        app.sessions.current.transcript.len(),
        VIEWABLE_SCROLLBACK_CAP,
        "the fill leaves the window at its cap"
    );
    let _out = render_text(&app, 80, 24);
    app.scroll_transcript_line_up(3);
    let _out = render_text(&app, 80, 24);
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("response").into(),
    )));
    assert_eq!(app.new_message_count().count, 1);
    // One row past the cap while scrolled back: trim skips a scrolled-back
    // reader, so the line accumulates past the cap rather than draining. The
    // echo rows live in the frame log (frontend Echo frames), and the log is
    // bounded by bytes rather than by this row cap, so rebuild re-folds the
    // aged-out echo frame too: one extra row versus the old direct-push model.
    app.push_transcript_line(TranscriptLine::User("one past the cap".into()));
    assert_eq!(
        app.sessions.current.transcript.len(),
        VIEWABLE_SCROLLBACK_CAP + 3,
        "trim skips while scrolled back, so the line accumulates"
    );
    // The count is frame-based, so a length change during scroll-away does
    // not zero it: it still names the frames since the snapshot.
    assert_eq!(
        app.new_message_count().count,
        1,
        "the frame-based count is independent of the transcript length"
    );
    // The cap holds at the tail: resume trims the accumulated rows back.
    app.scroll_transcript_follow_tail();
    assert_eq!(
        app.sessions.current.transcript.len(),
        VIEWABLE_SCROLLBACK_CAP,
        "resume-to-tail trims back to the cap"
    );
    assert!(
        app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::User(s) if s == "one past the cap")),
        "the newest row survives the resume trim"
    );
    assert!(
        !app.sessions
            .current
            .transcript
            .iter()
            .any(|l| matches!(l, TranscriptLine::User(s) if s == "filler line 1")),
        "the oldest row the resume trim drops leaves the window"
    );
    // Resume cleared the scroll-away snapshot, so the count returns to zero.
    assert_eq!(
        app.new_message_count().count,
        0,
        "resume clears the scroll-away snapshot"
    );
}

/// Returning to the tail from a scrolled-back position shows the live tail
/// again and clears the scroll-away affordance, while the parked view hides the
/// tail and offers the jump badge. The rendered screen, not an internal field,
/// is what the reader acts on, so the assertion reads the frame.
#[test]
fn test_follow_tail_shows_newest() {
    let mut app = app_scrolled_back();
    // Scrolled back: the tail row is off screen and the jump badge is shown.
    let parked = render_text(&app, 80, 24);
    assert!(
        parked.contains("Jump to bottom"),
        "a parked view offers the jump badge:\n{parked}"
    );
    assert!(
        !parked.contains("history line 49"),
        "the newest row scrolls off screen while parked:\n{parked}"
    );

    // Back at the tail: the newest row is on screen and the badge is gone.
    app.scroll_transcript_follow_tail();
    let tail = render_text(&app, 80, 24);
    assert!(
        tail.contains("history line 49"),
        "the newest row is visible again at the tail:\n{tail}"
    );
    assert!(
        !tail.contains("Jump to bottom"),
        "the jump badge clears once the view follows the tail:\n{tail}"
    );
}

/// A line-down step that reaches the tail settles the view the same way the
/// follow-tail action does: the newest row is on screen and the jump badge
/// clears. This exercises the line-down path to the tail, not only the explicit
/// follow.
#[test]
fn test_line_down_settles_tail() {
    let mut app = app_scrolled_back();
    let parked = render_text(&app, 80, 24);
    assert!(
        !parked.contains("history line 49"),
        "the parked view starts off the tail:\n{parked}"
    );

    app.scroll_transcript_line_down(80);
    let tail = render_text(&app, 80, 24);
    assert!(
        tail.contains("history line 49"),
        "a line-down that crosses to the tail shows the newest row:\n{tail}"
    );
    assert!(
        !tail.contains("Jump to bottom"),
        "the jump badge clears once a line-down reaches the tail:\n{tail}"
    );
}

/// A second scroll-away while already scrolled back must not reset the
/// baseline (null guard) — otherwise the count would drop on every wheel
/// notch after the first.
#[test]
fn test_rescroll_keeps_count() {
    let mut app = app_scrolled_back();
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(
        agent_msg("response").into(),
    )));
    let snapshot = app
        .ui
        .transcript_view
        .unseen_since
        .clone()
        .expect("snapshot taken");
    // A second scroll-away: was already not following, so the null guard
    // keeps the original baseline.
    app.scroll_transcript_line_up(3);
    assert_eq!(
        app.ui.transcript_view.unseen_since,
        Some(snapshot),
        "second scroll-away must not reset the baseline"
    );
    assert_eq!(app.new_message_count().count, 1);
}

/// Clicking the label returns to the tail and clears the snapshot.
/// Hit-tested before the transcript surface so the click does not start a
/// drag-selection on the row under it.
#[test]
fn test_click_label_jumps() {
    let mut app = app_scrolled_back();
    // The idle-state text names the bottom so the label reads as a
    // clickable affordance, not just a status hint.
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Jump to bottom"),
        "idle label should carry the jump action:\n{out}"
    );
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    assert!(
        rect.height > 0 && rect.width > 0,
        "label visible when scrolled back"
    );
    let px = rect.x + rect.width / 2;
    let py = rect.y;
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), px, py),
    );
    assert!(
        app.whole_scroll().is_following_tail(),
        "click returns to the tail"
    );
    assert!(
        app.ui.transcript_view.unseen_since.is_none(),
        "click clears the scroll-away snapshot"
    );
}

/// A click on the blank cell beside the label must NOT jump — it falls
/// through to the transcript surface, since the hit rect is the label span
/// rather than the full row.
#[test]
fn test_label_side_falls_through() {
    let mut app = app_scrolled_back();
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    assert!(
        rect.width < 80,
        "the hit rect is the label span, not the full row"
    );
    // Click the far-left cell of the label row, outside the label span.
    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), 0, rect.y),
    );
    assert!(
        !app.whole_scroll().is_following_tail(),
        "click beside the label must not jump to the tail"
    );
}

/// A scroll-up on a transcript that fits one viewport or less must not break
/// follow-tail (max_top == 0 guard), so no ghost label appears while the view
/// is already at the bottom.
#[test]
fn test_short_transcript_no_label() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.system_line("only one line");
    let _out = render_text(&app, 80, 24);
    app.scroll_transcript_line_up(3);
    assert!(
        app.whole_scroll().is_following_tail(),
        "short transcript scroll keeps follow-tail"
    );
    let _out = render_text(&app, 80, 24);
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    assert_eq!(rect.height, 0, "no ghost label on a short transcript");
}

/// While following the tail (the default), the label is hidden.
#[test]
fn test_label_hidden_following() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..50 {
        app.system_line(format!("line {i}"));
    }
    let _out = render_text(&app, 80, 24);
    assert!(
        app.whole_scroll().is_following_tail(),
        "default follows the tail"
    );
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    assert_eq!(rect.height, 0, "label hidden while following the tail");
}

/// A single wheel-up notch from the tail must move the visible content (not
/// just surface the label). This is the full path — event -> line_up ->
/// render -> output — so a regression that breaks follow but leaves the
/// viewport pinned at the tail is caught here, not just at the offset
/// arithmetic.
#[test]
fn test_wheel_moves_content() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..50 {
        app.system_line(format!("history line {i:02}"));
    }
    let out_before = render_text(&app, 80, 24);
    let cap = app.whole_scroll().cap.get();
    let top_before = app.whole_scroll().top_offset();
    // Wheel up one notch in the middle of the transcript area.
    handle_mouse(&mut app, mouse(MouseEventKind::ScrollUp, 40, 12));
    let top_after = app.whole_scroll().top_offset();
    assert!(
        !app.whole_scroll().is_following_tail(),
        "wheel up breaks follow-tail"
    );
    assert!(
        top_after < top_before,
        "first wheel notch must move the top toward older rows ({top_before} -> {top_after}, cap={cap})"
    );
    let out_after = render_text(&app, 80, 24);
    assert_ne!(
        out_before, out_after,
        "rendered content must change after the first wheel notch"
    );
}

fn user_msg(text: &str) -> TranscriptFrame {
    TranscriptFrame::Session(SessionUpdate::UserMessageChunk(ContentChunk::new(
        ContentBlock::Text { text: text.into() },
    )))
}

/// Deliver one frame through the production path.
fn pump(app: &mut App, frame: TranscriptFrame) {
    app.handle_agent_message(SessionMessage::Event(ServerEvent::Frame(frame.into())));
}

/// An anchor frame the byte budget evicted leaves the label counting the
/// messages the window still shows and reporting the count as a floor, rather
/// than reading zero new messages because the frames it stood on are gone.
#[test]
fn test_floor_count_after_drain() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let text = "x".repeat(100);
    for i in 0..500 {
        pump(&mut app, user_msg(&format!("u{i} {text}")));
        pump(&mut app, agent_msg(&format!("a{i} {text}")));
    }
    // The user scrolls back from the tail: the anchor is the frame count then.
    app.ui.transcript_view.unseen_since = Some(EventCursor::Local(1000));
    app.sessions
        .current
        .transcript
        .set_resident_byte_budget(1024);
    for i in 500..800 {
        pump(&mut app, user_msg(&format!("u{i} {text}")));
        pump(&mut app, agent_msg(&format!("a{i} {text}")));
    }
    let base = app.sessions.current.transcript.frame_window_start();
    let new = app.new_message_count();
    assert!(
        base > 1000,
        "the drain evicted the anchor frame: base={base}"
    );
    assert!(
        new.count > 0,
        "the label counts the messages the window still shows: {new:?}"
    );
    assert!(new.is_lower_bound, "a gone anchor reports a floor");
    // The park names the row it stands on from the rows a draw built; without
    // the draw the viewport keeps following the tail and the marker is not
    // the thing under test here.
    drop(render_text(&app, 80, 24));
    app.park_scroll_at(0);
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("+ new messages"),
        "a floor count renders with the + marker:\n{out}"
    );
}

/// Scrolling into a multi-line CJK user prompt leaves its bottom visible row
/// and gray background band intact because the jump badge sits on the input
/// border below the transcript rather than cutting into the row.
#[test]
fn test_user_row_band_intact() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let prompt = (0..30)
        .map(|i| format!("第{i:02}行 核对归因结论与中文字段边界完整显示不撕裂"))
        .collect::<Vec<_>>()
        .join("\n");
    app.push_transcript_line(TranscriptLine::User(prompt));
    app.push_transcript_line(TranscriptLine::Agent("done".into()));
    let _out = render_text(&app, 80, 16);
    app.scroll_transcript_line_up(5);
    let buf = render_buffer(&app, 80, 16);
    let t = app.ui.frame.layout.transcript_rect.get();
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    assert_eq!(
        rect.y,
        t.y + t.height,
        "badge sits on the input top border below the transcript"
    );
    let bottom_y = t.y + t.height - 1;
    let gaps: Vec<_> = (t.x..t.x + t.width - 1)
        .filter(|x| {
            let cont = *x > t.x
                && buf
                    .cell((*x - 1, bottom_y))
                    .is_some_and(|c| UnicodeWidthStr::width(c.symbol()) > 1);
            !cont
                && buf
                    .cell((*x, bottom_y))
                    .is_none_or(|c| c.style().bg != Some(Color::Indexed(238)))
        })
        .collect();
    assert!(
        gaps.is_empty(),
        "bottom user row has no black tear: {gaps:?}"
    );
    assert_eq!(
        buf.cell((t.x + t.width - 1, bottom_y))
            .and_then(|c| c.style().bg),
        Some(Color::Reset),
        "rightmost edge column keeps default background"
    );
}

/// A tab in a user prompt expands to the next four-column stop before the
/// band padding is measured, so a row mixing a tab and wide glyphs keeps its
/// background flush to the right edge and leaves the last column clear.
#[test]
fn test_user_row_tab_band() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.push_transcript_line(TranscriptLine::User("a\t\u{4e2d}\u{6587}".into()));
    let buf = render_buffer(&app, 40, 12);
    let t = app.ui.frame.layout.transcript_rect.get();
    let row_text = |y: u16| -> String {
        (t.x..t.x + t.width)
            .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
            .collect()
    };
    let y = (t.y..t.y + t.height)
        .find(|&y| row_text(y).contains('\u{4e2d}'))
        .expect("prompt row");
    let text = row_text(y);
    assert!(text.contains("> a   \u{4e2d}"), "tab expanded: {text:?}");
    for x in t.x..t.x + t.width - 1 {
        let cont = x > t.x
            && buf
                .cell((x - 1, y))
                .is_some_and(|c| UnicodeWidthStr::width(c.symbol()) > 1);
        if cont {
            continue;
        }
        let bg = buf.cell((x, y)).and_then(|c| c.style().bg);
        assert_eq!(
            bg,
            Some(Color::Indexed(238)),
            "column {x} of the band is filled: {text:?}"
        );
    }
    assert_eq!(
        buf.cell((t.x + t.width - 1, y)).and_then(|c| c.style().bg),
        Some(Color::Reset),
        "rightmost edge column keeps the default background"
    );
}

/// A row handed directly to the user band renderer still expands its tabs
/// before measuring the padding, so the band padding reaches the right edge.
#[test]
fn test_user_row_tab_direct() {
    let line = user_row("a\t\u{4e2d}\u{6587}", "", false, 20);
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let expected = format!("a   \u{4e2d}\u{6587}{}", " ".repeat(12));
    assert_eq!(text, expected);
    assert_eq!(UnicodeWidthStr::width(text.as_str()), 20);
    assert_eq!(
        line.spans.last().expect("edge").style.bg,
        Some(Color::Reset)
    );
}

#[test]
fn test_badge_pointer_and_click() {
    let mut app = app_scrolled_back();
    let down = detect_glyph_set().down_mark();
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains(&format!("Jump to bottom (click) {down}")),
        "idle badge shows click affordance and down mark:\n{out}"
    );
    let buf = render_buffer(&app, 80, 24);
    let rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    let rest_cell = buf.cell((rect.x + 1, rect.y)).expect("badge cell");
    assert_eq!(rest_cell.style().bg, Some(Color::Indexed(238)));

    assert!(
        !handle_mouse(&mut app, mouse(MouseEventKind::Moved, 0, 0)),
        "motion outside badge must not request a redraw"
    );
    assert!(
        handle_mouse(&mut app, mouse(MouseEventKind::Moved, rect.x + 2, rect.y)),
        "entering badge must request one redraw"
    );
    assert!(
        !handle_mouse(&mut app, mouse(MouseEventKind::Moved, rect.x + 3, rect.y)),
        "steady motion inside badge must not request another redraw"
    );

    let active_buf = render_buffer(&app, 80, 24);
    let active_cell = active_buf
        .cell((rect.x + 1, rect.y))
        .expect("highlighted badge cell");
    assert_eq!(active_cell.style().bg, Some(Color::Indexed(240)));
    assert!(active_cell.style().add_modifier.contains(Modifier::BOLD));

    handle_mouse(
        &mut app,
        mouse(MouseEventKind::Down(MouseButton::Left), rect.x + 2, rect.y),
    );
    assert!(app.whole_scroll().is_following_tail());

    app.scroll_transcript_line_up(3);
    let reopened = render_buffer(&app, 80, 24);
    let next_rect = app.ui.frame.layout.jump_to_bottom_rect.get();
    assert_eq!(
        reopened
            .cell((next_rect.x + 1, next_rect.y))
            .and_then(|c| c.style().bg),
        Some(Color::Indexed(238)),
        "clicking badge clears highlight before next scroll-back"
    );
}

#[test]
fn test_tool_activity_floors_count() {
    let mut app = app_scrolled_back();
    let down = detect_glyph_set().down_mark();
    pump(&mut app, tool_call_frame("c1"));
    pump(&mut app, tool_call_frame("c2"));
    let during_tools = render_text(&app, 80, 24);
    assert!(
        during_tools.contains(&format!("1 new message (click) {down}")),
        "unseen tool sequence floors badge at one message:\n{during_tools}"
    );

    pump(&mut app, tool_result_frame("c2"));
    pump(&mut app, agent_msg("first prose after tools"));
    let first_prose = render_text(&app, 80, 24);
    assert!(
        first_prose.contains(&format!("1 new message (click) {down}")),
        "first prose reply keeps count at one:\n{first_prose}"
    );

    pump(&mut app, tool_result_frame("c3"));
    pump(&mut app, agent_msg("second prose reply"));
    let second_prose = render_text(&app, 80, 24);
    assert!(
        second_prose.contains(&format!("2 new messages (click) {down}")),
        "second prose reply advances count to two:\n{second_prose}"
    );
}

#[test]
fn test_park_captures_unseen_baseline() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    for i in 0..40 {
        app.system_line(format!("row {i}"));
    }
    drop(render_text(&app, 80, 16));
    app.park_scroll_at(0);
    pump(&mut app, agent_msg("reply after direct park"));
    let parked_out = render_text(&app, 80, 16);
    assert!(
        parked_out.contains("1 new message (click)"),
        "direct park must capture unseen baseline:\n{parked_out}"
    );

    app.scroll_transcript_follow_tail();
    drop(render_text(&app, 80, 16));
    app.pin_transcript_top();
    pump(&mut app, agent_msg("reply after top hold"));
    assert_eq!(
        app.new_message_count().count,
        1,
        "holding top row on expand must capture unseen baseline"
    );
}
