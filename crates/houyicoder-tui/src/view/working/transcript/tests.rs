use crate::test_harness::render_text_staged;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::session_update::{ContentChunk, SessionUpdate};
use houyicoder_protocol::frontend::tasks::BackgroundTaskId;
use ratatui::layout::Rect;
use ratatui::style::Color;
use unicode_width::UnicodeWidthStr;

use crate::agent_message::fleet::FleetEntry;
use crate::agent_message::{ServerResponse, SessionMessage};
use crate::brief::tool_call_brief;
use crate::fold::{FoldGroup, ToolStats, compute_fold_groups};
use crate::git_operation::GitOperation;
use crate::records::{
    SubagentFinished, SubagentOutcome, TeammateView, ToolOutcome, TranscriptLine,
};
use crate::rows::row_set::{PreRendered, RowSet};
use crate::scroll::ScrollAnchor;
use crate::selection::RowRole;
use crate::state::App;
use crate::test_harness::{connect_session, render_buffer, render_text, working_app};
use crate::transcript::frame::TranscriptFrame;
use crate::view::SUCCESS_GREEN;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

use super::super::tail_rows::build_tail_rows;
use super::build_rows::{build_active_rows, build_prefix_rows, build_slots_rows};
use super::push_line_rows;
use crate::state::BashProgress;

fn bash_call(command: &str) -> TranscriptLine {
    TranscriptLine::Tool {
        name: "bash".into(),
        tool: "bash".into(),
        status: tool_call_brief("bash", &serde_json::json!({ "command": command })),
        invocation: command.into(),
        outcome: ToolOutcome::Success,
        call_id: "c1".into(),
        background_task: None,
        body: String::new(),
        is_diff: false,
    }
}

fn bash_result() -> TranscriptLine {
    TranscriptLine::Tool {
        name: "result".into(),
        tool: "bash".into(),
        status: String::new(),
        invocation: String::new(),
        outcome: ToolOutcome::Success,
        call_id: "c1".into(),
        background_task: None,
        body: String::new(),
        is_diff: false,
    }
}

/// The result of a tool call is the child row of that call, so no blank row
/// separates them: a gap would break the tree gutter and read as a separate
/// utterance. Only the line that opens a group gets the spacer.
#[test]
fn test_result_follows_call() {
    let app = working_app();
    let mut result = bash_result();
    if let TranscriptLine::Tool { body, .. } = &mut result {
        body.push_str("done");
    }
    let mut sink = RowSet::default();
    assert!(push_line_rows(
        &bash_call("make check"),
        None,
        None,
        60,
        &app,
        &mut sink
    ));
    let call_rows = sink.len();
    assert!(push_line_rows(&result, None, None, 60, &app, &mut sink));
    let rows = sink.rows();
    assert!(
        rows[call_rows]
            .1
            .starts_with(&format!("  {}  ", detect_glyph_set().result_gutter())),
        "the result row comes right after the call row: {:?}",
        rows.iter().map(|row| row.1.as_str()).collect::<Vec<_>>()
    );
}

/// A delegation head sits directly beneath the call row above it, with no
/// blank spacer, and opens with the standard result gutter slot.
#[test]
fn test_delegation_follows_call() {
    let app = working_app();
    let mut sink = RowSet::default();
    assert!(push_line_rows(
        &bash_call("delegate task"),
        None,
        None,
        60,
        &app,
        &mut sink
    ));
    let call_rows = sink.len();
    let delegation = TranscriptLine::Subagent {
        child_sid: "c1".into(),
        subagent_type: "explore".into(),
        summary: "found auth".into(),
        prompt: String::new(),
        folded_transcript: Vec::new(),
        color: None,
    };
    assert!(push_line_rows(&delegation, None, None, 60, &app, &mut sink));
    let rows = sink.rows();
    assert!(
        rows[call_rows]
            .1
            .starts_with(&format!("  {}  ", detect_glyph_set().result_gutter())),
        "the delegation row comes right after the call row: {:?}",
        rows.iter().map(|row| row.1.as_str()).collect::<Vec<_>>()
    );
}

/// The interrupt notice ends the turn it stopped, so it sits directly against
/// the message above instead of opening a block of its own.
#[test]
fn test_interrupt_follows_message() {
    let app = working_app();
    let mut sink = RowSet::default();
    assert!(push_line_rows(
        &TranscriptLine::User("go".into()),
        None,
        None,
        60,
        &app,
        &mut sink
    ));
    let message_rows = sink.len();
    assert!(push_line_rows(
        &TranscriptLine::Interrupted,
        None,
        None,
        60,
        &app,
        &mut sink
    ));
    let rows = sink.rows();
    assert!(
        rows[message_rows].1.contains("Interrupted"),
        "the notice comes right after the message it stopped: {:?}",
        rows.iter().map(|row| row.1.as_str()).collect::<Vec<_>>()
    );
}

#[test]
fn test_hint_single_line() {
    let mut app = working_app();
    let command = "ego-browser nodejs <<'EOF'\nconst task = 7\nEOF";
    app.sessions.current.transcript = vec![
        TranscriptLine::User("run it".into()),
        bash_call(command),
        bash_result(),
    ]
    .into();
    let out = render_text(&app, 32, 12);
    assert!(
        out.contains("  Ran 1 shell command"),
        "completed fold group indents two spaces without a leading marker:\n{out}"
    );
    let rows = app.ui.frame.layout.last_all_rows.borrow();
    let hint = rows
        .iter()
        .map(|(_, row)| row)
        .find(|row| row.contains(detect_glyph_set().result_gutter()))
        .expect("fold hint");
    assert!(!hint.contains('\n'), "hint must occupy one row: {hint:?}");
    assert!(
        hint.ends_with(detect_glyph_set().ellipsis()),
        "hidden body needs an ellipsis: {hint}"
    );
    assert!(
        UnicodeWidthStr::width(hint.as_str()) <= 32,
        "hint overflow: {hint}"
    );
}

#[test]
fn test_primary_markers_share_shape() {
    let mut app = working_app();
    let mut background_result = bash_result();
    if let TranscriptLine::Tool {
        background_task, ..
    } = &mut background_result
    {
        *background_task = Some(BackgroundTaskId(1));
    }
    app.sessions.current.transcript = vec![
        TranscriptLine::User("check".into()),
        TranscriptLine::Agent("First assistant reply".into()),
        TranscriptLine::Tool {
            name: "read".into(),
            tool: "read".into(),
            status: "src/lib.rs".into(),
            invocation: "src/lib.rs".into(),
            outcome: ToolOutcome::Success,
            call_id: "r1".into(),
            background_task: None,
            body: String::new(),
            is_diff: false,
        },
        TranscriptLine::Tool {
            name: "result".into(),
            tool: "read".into(),
            status: String::new(),
            invocation: String::new(),
            outcome: ToolOutcome::Success,
            call_id: "r1".into(),
            background_task: None,
            body: "ok".into(),
            is_diff: false,
        },
        bash_call("cargo test"),
        background_result,
        TranscriptLine::SubagentFinished(SubagentFinished {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            description: "audit".into(),
            outcome: SubagentOutcome::Finished,
            duration_ms: Some(2_000),
            tool_uses: 3,
        }),
    ]
    .into();

    let buf = render_buffer(&app, 80, 24);
    let t = app.ui.frame.layout.transcript_rect.get();
    let find_row = |needle: &str| -> u16 {
        (t.y..t.y + t.height)
            .find(|&y| {
                let row: String = (t.x..t.x + t.width)
                    .map(|x| buf.cell((x, y)).map_or(" ", |c| c.symbol()))
                    .collect();
                row.contains(needle)
            })
            .unwrap_or_else(|| panic!("missing row containing {needle:?}"))
    };

    let dot = detect_glyph_set().tool_marker();
    let agent_y = find_row("First assistant reply");
    let fold_y = find_row("Read 1 file");
    let tool_y = find_row("Bash(");
    let child_y = find_row("Agent \"audit\" finished");

    let agent_cell = buf.cell((t.x, agent_y)).expect("agent col 0");
    let fold_cell = buf.cell((t.x, fold_y)).expect("fold col 0");
    let tool_cell = buf.cell((t.x, tool_y)).expect("tool col 0");
    let child_cell = buf.cell((t.x, child_y)).expect("child col 0");

    assert_eq!(agent_cell.symbol(), dot);
    assert_ne!(agent_cell.style().fg, Some(SUCCESS_GREEN));
    assert_eq!(
        fold_cell.symbol(),
        " ",
        "completed fold summary must not draw a gray marker in col 0"
    );
    assert_eq!(tool_cell.symbol(), dot);
    assert_eq!(tool_cell.style().fg, Some(SUCCESS_GREEN));
    assert_eq!(child_cell.symbol(), dot);
    assert_eq!(child_cell.style().fg, Some(SUCCESS_GREEN));
}

#[test]
fn test_expand_shows_command() {
    let mut app = working_app();
    let command = "ego-browser nodejs <<'EOF'\nconst task = 7\nEOF";
    app.sessions.current.transcript = vec![
        TranscriptLine::User("run it".into()),
        bash_call(command),
        bash_result(),
    ]
    .into();
    app.ui
        .transcript_view
        .expanded
        .fold_groups
        .insert("c1#0".into());
    let out = render_text(&app, 32, 16);
    assert!(
        out.contains("const task = 7"),
        "expanded command body missing: {out}"
    );
    assert!(
        out.contains("EOF)"),
        "expanded command terminator missing: {out}"
    );
}

/// Entering a teammate view must swap the rendered transcript to the child's
/// rows. The slots cache keys on the parent transcript version, and entering
/// the view sets teammate_view without bumping that version, so the cache
/// stayed stale and the parent rows kept rendering after the user drilled in.
/// Regression for the cache-invalidation gap.
#[test]
fn test_teammate_drill_renders_child() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Subagent {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            summary: "did stuff".into(),
            prompt: String::new(),
            folded_transcript: vec![TranscriptLine::Agent("child marker line".into())],
            color: None,
        });
    drop(render_text(&app, 80, 24));
    app.enter_teammate_view_for_sid("c1", false);
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("child marker line"),
        "teammate view must render the child transcript, not the parent: {out}"
    );
}

/// Exiting a teammate view restores the parent transcript. The exit clears
/// teammate_view and bumps the version so the cache rebuilds from the parent
/// — without the bump, the child rows would linger on screen after exit.
#[test]
fn test_exit_teammate_restores_parent() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("parent line".into()));
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Subagent {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            summary: "did stuff".into(),
            prompt: String::new(),
            folded_transcript: vec![TranscriptLine::Agent("child marker line".into())],
            color: None,
        });
    drop(render_text(&app, 80, 24));
    app.enter_teammate_view_for_sid("c1", false);
    drop(render_text(&app, 80, 24));
    app.exit_teammate_view();
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("parent line"),
        "exit restores the parent transcript: {out}"
    );
    assert!(
        !out.contains("child marker line"),
        "child rows must not linger after exit: {out}"
    );
}

/// A fetched child transcript must render once the fetch lands, not stay
/// frozen on the (empty) view held at enter. The fill path bumps the version
/// so the cache rebuilds with the child rows.
#[test]
fn test_teammate_fill_renders_child() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Subagent {
            child_sid: "c1".into(),
            subagent_type: "explore".into(),
            summary: "did stuff".into(),
            prompt: String::new(),
            folded_transcript: Vec::new(),
            color: None,
        });
    drop(render_text(&app, 80, 24));
    // Enter with an empty fold: view opens empty, fetch fires.
    app.enter_teammate_view_for_sid("c1", true);
    drop(render_text(&app, 80, 24));
    // The fetch lands with the child's assistant text.
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(1),
        response: ServerResponse::ChildTranscript {
            child_sid: "c1".into(),
            frames: vec![TranscriptFrame::Session(SessionUpdate::AgentMessageChunk(
                ContentChunk::new(ContentBlock::Text {
                    text: "auth is in src/auth".into(),
                }),
            ))],
        },
    });
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("auth is in src/auth"),
        "fetched child transcript must render after the fill: {out}"
    );
}

/// A steering message typed into a running viewed child pushes an
/// optimistic echo into the view. That push mutates the viewed transcript, so
/// the cache must rebuild or the echo stays invisible until the next
/// turn-boundary refetch lands. Regression for the steering-echo bump site.
#[test]
fn test_steer_echo_renders() {
    let mut app = working_app();
    connect_session(&mut app);
    app.sessions
        .current
        .capabilities
        .fleet
        .entries
        .push(FleetEntry {
            agent_id: "c1".into(),
            subagent_type: "explore".into(),
            description: String::new(),
            turn: 1,
            tokens: 50,
            tool_uses: 0,
            last_activity: None,
            outcome: None,
            completed_at: None,
            started_at: None,
            backend: None,
            foreground: false,
        });
    app.ui.teammate_view = Some(TeammateView {
        child_sid: "c1".into(),
        ..Default::default()
    });
    drop(render_text(&app, 80, 24));
    app.spawn_run("steer the child".into());
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("steer the child"),
        "the steering echo must render in the teammate view: {out}"
    );
}

#[test]
fn test_cache_version_stable_idle() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("hello".into()));
    app.sessions.current.transcript.bump_revision();
    let out1 = render_text(&app, 80, 24);
    assert!(
        !app.ui.renderer.slots.rebuilds_for(&app, 80),
        "the first render should build the cache"
    );
    let out2 = render_text(&app, 80, 24);
    assert_eq!(out1, out2, "second render should match (cache hit)");
}

/// The spinner is separated from the transcript above it by a blank row. The
/// cached transcript rows and the per-frame live rows are built by two
/// different functions, so the live builder has to be told the transcript is
/// non-empty; when it is not, the blank row silently disappears and the
/// spinner butts up against the last user line.
#[test]
fn test_spinner_keeps_blank_above() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("hello".into()));
    app.start_run_for_test(0);
    let out = render_text(&app, 80, 24);
    let rows: Vec<&str> = out.lines().collect();
    let spinner = rows
        .iter()
        .position(|r| r.contains("Working…"))
        .expect("the spinner row should render while the agent is busy");
    assert!(
        rows[spinner - 1].trim().is_empty(),
        "a blank row should separate the transcript from the spinner, got:\n{out}"
    );
    assert!(
        rows[spinner - 2].contains("hello"),
        "the user line should sit directly above that blank row, got:\n{out}"
    );
}

/// While a teammate view is open, the parent's streaming text must not leak
/// into the child's view. build_tail_rows suppresses all tail rows
/// when teammate_view is Some, so even with live_active + non-empty
/// live_assistant_text the result is zero rows.
#[test]
fn test_view_hides_tail() {
    let mut app = working_app();
    app.start_run_for_test(0);
    {
        let p = app.run_progress_mut().expect("active run");
        p.live_active = true;
        p.live_assistant_text = "parent streaming text".into();
    }
    app.ui.teammate_view = Some(TeammateView {
        child_sid: "c1".into(),
        ..Default::default()
    });
    let live = build_tail_rows(Rect::new(0, 0, 80, 24), &app, false);
    assert!(
        live.is_empty(),
        "live rows must be empty in teammate view, got {} rows: {:?}",
        live.len(),
        live.rows()
    );
}

/// A bash command whose grep pattern contains a git verb must render a
/// non-empty summary above its fold hint, never an empty line or dangling hint.
#[test]
fn test_grep_summary_above_hint() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Agent("waiting for task".into()));
    let cmd = r#"cd /path && git log --oneline -1; ps -ax | grep -E "check_code|run_tests|git commit" | grep -v grep | wc -l"#;
    app.sessions.current.transcript.push(bash_call(cmd));
    app.sessions.current.transcript.push(bash_result());
    let groups = compute_fold_groups(app.sessions.current.transcript.lines(), false);
    *app.sessions.current.transcript.fold_groups_mut() = groups;

    let out = render_text(&app, 80, 24);
    let rows: Vec<&str> = out.lines().collect();
    let hint_idx = rows
        .iter()
        .position(|r| r.contains(detect_glyph_set().result_gutter()))
        .expect("fold hint row should render");
    assert!(hint_idx >= 1, "hint row must not be the first row");
    let summary_row = rows[hint_idx - 1];
    assert!(
        !summary_row.trim().is_empty(),
        "the row above the fold hint must be a non-empty summary, not a blank line; got:\n{out}"
    );
    assert!(
        summary_row.contains("directory") || summary_row.contains("shell command"),
        "the summary must name the bucket; got:\n{out}"
    );
    assert_eq!(
        app.fold_aware_rows(None),
        build_slots_rows(Rect::new(0, 0, 80, 24), &app).len(),
        "fold_aware_rows count must match rendered slots count"
    );
}

/// A fold group with has_summary false is completely skipped by both the
/// row counter and the renderer, emitting no spacer, no summary row, and
/// no dangling fold hint.
#[test]
fn test_empty_fold_group_skipped() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Agent("waiting for task".into()));
    app.sessions.current.transcript.push(bash_call("git push"));
    app.sessions.current.transcript.push(bash_result());
    let empty_group = FoldGroup {
        key: "c1#0".into(),
        call_id: "c1".into(),
        start: 1,
        end: 3,
        stats: ToolStats::default(),
        active: false,
        hint: Some("$ git push".into()),
        git_operations: vec![GitOperation {
            commit: None,
            push: None,
            branch: None,
            pr: None,
        }],
    };
    *app.sessions.current.transcript.fold_groups_mut() = vec![empty_group];

    let rows = build_slots_rows(Rect::new(0, 0, 80, 24), &app);
    let gutter = detect_glyph_set().result_gutter();
    assert!(
        !rows.rows().iter().any(|r| r.1.contains(gutter)),
        "empty fold group must emit no hint row"
    );
    assert_eq!(
        app.fold_aware_rows(None),
        rows.len(),
        "fold_aware_rows must match rendered row count when group has no summary"
    );
}

mod calls;
mod compaction;
mod emphasis;
mod scrollback;

fn diff_result(call_id: &str, file: &str, body: &str) -> TranscriptLine {
    TranscriptLine::Tool {
        name: "result".into(),
        tool: "edit".into(),
        status: String::new(),
        invocation: file.into(),
        outcome: ToolOutcome::Success,
        call_id: call_id.into(),
        background_task: None,
        body: body.into(),
        is_diff: true,
    }
}

/// A diff row defers its colour to the draw: building it records a handle to
/// the block's diff rows and runs no highlighter. The count path and the build
/// path share this, so a rebuild of a transcript full of diffs costs no syntax
/// colouring until a row reaches the viewport.
#[test]
fn test_diff_rows_defer_highlight() {
    let app = working_app();
    let body = "edit src/lib.rs\n@@ -1,3 +1,3 @@\n context line\n-removed line\n+added line";
    let mut sink = RowSet::default();
    assert!(push_line_rows(
        &diff_result("c1", "src/lib.rs", body),
        None,
        None,
        60,
        &app,
        &mut sink
    ));
    assert_eq!(
        app.ui.renderer.lines.borrow().diff_colour_runs(),
        0,
        "building diff rows runs no highlighter"
    );
    let pre = sink.pre_rendered();
    let diff_handles = pre
        .iter()
        .filter(|p| matches!(p, PreRendered::Diff { .. }))
        .count();
    assert!(diff_handles > 0, "diff rows carry deferred handles");
    assert_eq!(
        diff_handles,
        pre.iter()
            .filter(|p| !matches!(p, PreRendered::None))
            .count(),
        "the only pre-rendered diff rows are deferred handles, none coloured at build"
    );
}

/// A viewport over many diff blocks colours only the blocks it shows: a
/// transcript of thirty separate diff results, drawn one screen tall showing
/// just the tail, runs the block highlighter far fewer than thirty times. A
/// repeat draw of the same screen adds no further colouring (the blocks are
/// already cached).
#[test]
fn test_viewport_limits_diff_highlight() {
    let mut app = working_app();
    let body = "edit src/lib.rs\n@@ -1,5 +1,5 @@\n context\n-gone one\n+new one\n context\n-gone two\n+new two";
    for i in 0..30 {
        app.transcript_mut()
            .push(diff_result(&format!("c{i}"), &format!("src/f{i}.rs"), body));
    }
    app.bump_transcript_version();
    let _screen = render_buffer(&app, 80, 30);
    let first = app.ui.renderer.lines.borrow().diff_colour_runs();
    assert!(
        first > 0 && first < 30,
        "only the diff blocks the viewport shows are coloured, got {first} of 30"
    );
    let _again = render_buffer(&app, 80, 30);
    assert_eq!(
        app.ui.renderer.lines.borrow().diff_colour_runs(),
        first,
        "a repeat draw of the same screen colours nothing new"
    );
}

/// A diff row nested inside an expanded subagent block carries the block
/// background shading: its lazy syntax colours resolve as usual and the
/// expanded-block background patches over them, so the diff stays readable
/// while the whole delegation reads as one shaded block.
#[test]
fn test_diff_row_expanded_subagent() {
    let mut app = working_app();
    let child_sid = "sub_audit";
    app.transcript_mut().push(TranscriptLine::Subagent {
        child_sid: child_sid.into(),
        subagent_type: "worker".into(),
        summary: "fixing code".into(),
        prompt: "task".into(),
        folded_transcript: vec![diff_result(
            "sub_c1",
            "src/worker.rs",
            "Added 1 line, removed 1 line\n@@ -1,1 +1,1 @@\n-old_sub\n+new_sub_target",
        )],
        color: None,
    });
    app.ui
        .transcript_view
        .toggle_subagent(child_sid.to_string());
    app.bump_transcript_version();

    let buf = render_buffer(&app, 100, 24);
    let mut found_target = false;
    for y in 0..24 {
        let mut row_text = String::new();
        for x in 0..100 {
            if let Some(cell) = buf.cell((x, y)) {
                row_text.push_str(cell.symbol());
            }
        }
        if let Some(pos) = row_text.find("new_sub_target") {
            found_target = true;
            let cell_x = pos as u16;
            let cell = buf.cell((cell_x, y)).expect("target cell exists");
            assert_eq!(
                cell.style().bg,
                Some(Color::Rgb(28, 38, 32)),
                "lazy diff addition row preserves its green bar background under patch_style"
            );
            let summary_cell = buf.cell((4, y - 3)).expect("summary cell exists");
            assert_eq!(
                summary_cell.style().bg,
                Some(Color::Indexed(238)),
                "unshaded rows in the expanded delegation receive the user_bg gray background"
            );
            break;
        }
    }
    assert!(
        found_target,
        "rendered buffer contains the subagent diff row"
    );
}
fn receipt_rows(app: &App, line: &TranscriptLine, width: u16) -> Vec<String> {
    let mut sink = RowSet::default();
    assert!(push_line_rows(line, None, None, width, app, &mut sink));
    sink.rows().iter().map(|row| row.1.to_string()).collect()
}

/// A receipt row sheds whole trailing segments before truncation, and keeps
/// exactly one rendered row at every width.
#[test]
fn test_receipt_sheds_segments() {
    let app = working_app();
    let line = TranscriptLine::ThoughtFor {
        ms: Some(5_000),
        reasoning: Some("weighing".into()),
        turn_ms: Some(34_000),
        completed_at_ms: Some(1_700_000_000_000),
        turn_id: "t1".into(),
    };
    let full = receipt_rows(&app, &line, 80);
    assert_eq!(full.len(), 1);
    assert!(full[0].contains("done "), "full row: {:?}", full[0]);
    let no_done = receipt_rows(&app, &line, 44);
    assert_eq!(no_done.len(), 1);
    assert!(no_done[0].contains("worked for 34s"), "{:?}", no_done[0]);
    assert!(!no_done[0].contains("done "), "{:?}", no_done[0]);
    assert!(
        no_done[0].contains(detect_glyph_set().expand_mark()),
        "{:?}",
        no_done[0]
    );
    let thought_only = receipt_rows(&app, &line, 30);
    assert_eq!(thought_only.len(), 1);
    assert!(
        thought_only[0].contains("Thought for 5s"),
        "{:?}",
        thought_only[0]
    );
    assert!(
        !thought_only[0].contains("worked for"),
        "{:?}",
        thought_only[0]
    );
    assert!(
        thought_only[0].contains(detect_glyph_set().expand_mark()),
        "{:?}",
        thought_only[0]
    );
    let no_suffix = receipt_rows(&app, &line, 17);
    assert_eq!(no_suffix.len(), 1);
    assert!(
        no_suffix[0].contains("Thought for 5s"),
        "{:?}",
        no_suffix[0]
    );
    assert!(
        !no_suffix[0].contains(detect_glyph_set().expand_mark()),
        "{:?}",
        no_suffix[0]
    );
    let truncated = receipt_rows(&app, &line, 10);
    assert_eq!(truncated.len(), 1);
    assert!(
        UnicodeWidthStr::width(truncated[0].as_str()) <= 10,
        "narrow row fits: {:?}",
        truncated[0]
    );
}

/// A work-only receipt sheds its finish time first and keeps the work phrase.
#[test]
fn test_work_row_keeps_work() {
    let app = working_app();
    let line = TranscriptLine::ThoughtFor {
        ms: None,
        reasoning: None,
        turn_ms: Some(45_000),
        completed_at_ms: Some(1_700_000_000_000),
        turn_id: "t1".into(),
    };
    let wide = receipt_rows(&app, &line, 80);
    assert_eq!(wide.len(), 1);
    assert!(wide[0].contains("Worked for 45s"), "{:?}", wide[0]);
    assert!(wide[0].contains("done "), "{:?}", wide[0]);
    let narrow = receipt_rows(&app, &line, 20);
    assert_eq!(narrow.len(), 1);
    assert!(narrow[0].contains("Worked for 45s"), "{:?}", narrow[0]);
    assert!(!narrow[0].contains("done "), "{:?}", narrow[0]);
}

/// A long turn renders one receipt row carrying thought, work, and finish
/// time in that order, with the expand suffix on the same row.
#[test]
fn test_long_turn_renders_milestone() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::ThoughtFor {
            ms: Some(33_000),
            reasoning: Some("weighing the change".into()),
            turn_ms: Some(2_650_000),
            completed_at_ms: None,
            turn_id: "t1".into(),
        });
    let text = render_text(&app, 100, 30);
    let thought = text
        .find("Thought for 33s")
        .unwrap_or_else(|| panic!("the thought row renders: {text}"));
    let work = text
        .find("worked for 44m 10s")
        .unwrap_or_else(|| panic!("the work renders on the same row: {text}"));
    assert!(thought < work, "the work follows its thought label: {text}");
    assert!(
        text.lines().any(|line| {
            line.contains("Thought for 33s") && line.contains(detect_glyph_set().expand_mark())
        }),
        "the receipt keeps its expand suffix: {text}"
    );
}

/// The lines the split-versus-whole test renders: a finished turn before the
/// boundary (a collapsed tool group, a memory notice, and a thought row with a
/// turn id) and a running turn after it (a hanging bash, a plain agent line, a
/// memory notice, a thought row, and a finished delegation naming a traced
/// child). Both halves carry a turn id, a fold group, a notice, and a
/// pre-rendered row, so a split that dropped any of them would diverge.
fn split_corpus() -> Vec<TranscriptLine> {
    vec![
        TranscriptLine::User("first turn".into()),
        bash_call("make verify"),
        bash_result(),
        TranscriptLine::System("Memory saved from primary: 2 changes · /memory".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(800),
            reasoning: Some("first turn work".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
        TranscriptLine::User("second turn".into()),
        bash_call("sleep 100"),
        TranscriptLine::Agent("working on it".into()),
        TranscriptLine::System("Memory saved from primary: 1 change · /memory".into()),
        TranscriptLine::ThoughtFor {
            ms: Some(1_200),
            reasoning: Some("checked the split".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t2".into(),
        },
        TranscriptLine::SubagentFinished(SubagentFinished {
            child_sid: "c2".into(),
            subagent_type: "explore".into(),
            description: "audit".into(),
            outcome: SubagentOutcome::Finished,
            duration_ms: Some(2_000),
            tool_uses: 3,
        }),
    ]
}

/// A split build produces exactly the rows a whole build does: the frozen
/// prefix joined to the active tail renders the same text, identities, call
/// ids, fold keys, groups, turn ids, traced children, and pre-rendered lines as
/// one whole-range build over the same corpus.
#[test]
fn test_split_matches_whole() {
    let mut app = working_app();
    for line in split_corpus() {
        app.sessions.current.transcript.push(line);
    }
    let boundary = 5;
    app.sessions
        .current
        .transcript
        .current_turn_mut()
        .line_index = boundary;

    let whole = build_slots_rows(Rect::new(0, 0, 80, 24), &app);
    let (prefix, _, notice_count, _) = build_prefix_rows(Rect::new(0, 0, 80, 24), &app);
    let active = build_active_rows(
        Rect::new(0, 0, 80, 24),
        &app,
        !prefix.is_empty(),
        notice_count,
    );
    let mut split = prefix;
    split.append(active);

    // The corpus must exercise the arrays it compares: a row carrying a turn
    // id and a row naming a traced child on each side of the boundary, or the
    // two assertions below pass on a corpus that never sets them.
    assert!(
        whole.turn_ids().iter().any(Option::is_some),
        "the corpus carries a turn id for the split to preserve"
    );
    assert!(
        whole.trace_children().iter().any(Option::is_some),
        "the corpus names a traced child for the split to preserve"
    );
    assert!(
        whole.pre_rendered().iter().any(|p| *p != PreRendered::None),
        "the corpus pre-renders a row for the split to preserve"
    );

    assert_eq!(
        whole.text_rows(),
        split.text_rows(),
        "the split build renders the same text as the whole build"
    );
    assert_eq!(
        whole.row_ids(),
        split.row_ids(),
        "the split build names each row as the whole build does"
    );
    assert_eq!(
        whole.callids(),
        split.callids(),
        "the split build keeps each row's call id"
    );
    assert_eq!(
        whole.fold_keys(),
        split.fold_keys(),
        "the split build keeps each row's fold key, including the running bash"
    );
    assert_eq!(
        whole.expanded_group(),
        split.expanded_group(),
        "the split build keeps each row's enclosing group"
    );
    assert_eq!(
        whole.turn_ids(),
        split.turn_ids(),
        "the split build names each row's turn"
    );
    assert_eq!(
        whole.trace_children(),
        split.trace_children(),
        "the split build keeps each row's traced child"
    );
    assert_eq!(
        whole.pre_rendered(),
        split.pre_rendered(),
        "the split build pre-renders each row as the whole build does"
    );
}

/// A running bash call whose row sits below the turn boundary keeps the prefix
/// key sensitive to its ticker: the row's text moves with each tick, so the
/// prefix must rebuild when the ticker advances.
#[test]
fn test_prefix_bash_follows_tick() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("first".into()));
    app.sessions.current.transcript.push(bash_call("sleep 100"));
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("second".into()));
    app.sessions
        .current
        .transcript
        .current_turn_mut()
        .line_index = 2;
    app.start_run_for_test(0);
    app.run_progress_mut()
        .expect("a run is live")
        .tools
        .begin("c1".into());

    let (_, _, _, prefix_call_ids) = build_prefix_rows(Rect::new(0, 0, 80, 24), &app);
    let before = app.parent_slots_keys(80, false, 0, &prefix_call_ids).0;
    app.run_progress_mut()
        .expect("a run is live")
        .tools
        .note_tick(
            "c1".into(),
            BashProgress {
                elapsed_secs: 5,
                timeout_secs: None,
                tail: vec!["tick".into()],
            },
        );
    let after = app.parent_slots_keys(80, false, 0, &prefix_call_ids).0;
    assert_ne!(
        before, after,
        "a tick for a running prefix row moves the prefix key"
    );
}

/// A new frame that only extends the active turn leaves the prefix key still,
/// so the frozen prefix rows are reused rather than rebuilt. The prefix
/// revision moves only when a line before the turn boundary changes.
#[test]
fn test_active_append_keeps_prefix() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("first".into()));
    app.sessions
        .current
        .transcript
        .current_turn_mut()
        .line_index = 1;
    let before = app.parent_slots_keys(80, false, 0, &HashSet::new()).0;

    // A frame lands in the active turn and the whole-list revision moves, but
    // the lines before the boundary are untouched.
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Agent("reply".into()));
    app.sessions.current.transcript.bump_revision();
    let after = app.parent_slots_keys(80, false, 0, &HashSet::new()).0;

    assert_eq!(
        before, after,
        "an append past the turn boundary leaves the prefix key unchanged"
    );
}

/// An anchor taken at any row of the split cache resolves back to that row,
/// across the boundary between the frozen prefix and the active tail. A reader
/// that parked at the boundary row reads the same screen row after the list is
/// rebuilt, which is what keeps the viewport steady across an append.
#[test]
fn test_split_anchor_roundtrip() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("first".into()));
    app.sessions.current.transcript.push(bash_call("make"));
    app.sessions.current.transcript.push(bash_result());
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::Agent("reply".into()));
    app.sessions
        .current
        .transcript
        .current_turn_mut()
        .line_index = 3;
    app.sessions.current.transcript.bump_revision();

    let _text = render_text(&app, 80, 24);
    let cache = &app.ui.renderer.slots;
    let total = cache.len();
    assert!(total >= 2, "the corpus renders rows on both sides");
    for row in 0..total {
        let anchor = cache
            .anchor_at(row)
            .unwrap_or_else(|| panic!("row {row} of {total} has an anchor"));
        assert_eq!(
            cache.row_of(&anchor),
            Some(row),
            "row {row} resolves to itself across the split"
        );
    }
}

/// An anchor taken past the end of the frozen prefix's last line must clamp
/// to that line's own last row, not stand into the active tail below it. A
/// single row set clamps when a re-wrap or collapse shrinks the line; the split
/// build must keep that clamp at the segment boundary.
#[test]
fn test_prefix_end_anchor_clamps() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("first".into()));
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("second".into()));
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("third".into()));
    app.sessions
        .current
        .transcript
        .current_turn_mut()
        .line_index = 2;
    app.sessions.current.transcript.bump_revision();

    let _text = render_text(&app, 80, 24);
    let cache = &app.ui.renderer.slots;
    let prefix_len = app.ui.renderer.slots.prefix_len_for_test();
    let last = cache
        .anchor_at(prefix_len - 1)
        .expect("the prefix's last row has an anchor");
    let anchor = ScrollAnchor {
        row: last.row,
        char_offset: last.char_offset + 200,
    };
    let whole = build_slots_rows(Rect::new(0, 0, 80, 24), &app);
    let split_row = cache.row_of(&anchor).expect("the anchor resolves");
    let whole_row = whole
        .row_of(&anchor, true)
        .expect("the anchor resolves in the whole build");
    assert_eq!(
        split_row, whole_row,
        "a prefix-end anchor resolves the same split as whole"
    );
}

/// A repeat draw over an unchanged history reuses the slot cache shared segments
/// by pointer rather than copying the history again, and a repeat draw with a live
/// row still presents that row. The snapshot is rebuilt every frame, but its
/// stored halves are the same allocations, which is what makes the per-frame
/// cost a pointer bump. A test that bypasses the real terminal writer still
/// exercises the same per-frame composition, because the draw always stitches
/// from the cache segments; nothing here depends on frame state surviving.
#[test]
fn test_repeat_draw_shares_segments() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("hello".into()));
    app.sessions.current.transcript.push(bash_call("ls"));
    app.sessions.current.transcript.bump_revision();

    drop(render_text(&app, 80, 24));
    let (prefix_first, _) = app.ui.renderer.slots.segments();
    let first_rows: Vec<(RowRole, String)> = app
        .ui
        .frame
        .layout
        .last_all_rows
        .borrow()
        .iter()
        .cloned()
        .collect();

    drop(render_text(&app, 80, 24));
    let (prefix_second, _) = app.ui.renderer.slots.segments();
    assert!(
        Arc::ptr_eq(&prefix_first.text, &prefix_second.text),
        "an idle repeat draw reuses the same prefix allocation"
    );
    let second_rows: Vec<(RowRole, String)> = app
        .ui
        .frame
        .layout
        .last_all_rows
        .borrow()
        .iter()
        .cloned()
        .collect();
    assert_eq!(
        second_rows, first_rows,
        "an idle repeat draw presents the same rows"
    );

    // A live streaming row joins the stitched set. The first frame after the
    // run starts rebuilds the prefix because the busy flag moved; two later
    // frames with the run steady share that prefix, which is the streaming
    // case the per-frame stitch keeps cheap.
    app.start_run_for_test(0);
    {
        let p = app.run_progress_mut().expect("active run");
        p.live_active = true;
        p.live_assistant_text = "streaming".into();
    }
    drop(render_text(&app, 80, 24));
    let live_rows: Vec<(RowRole, String)> = app
        .ui
        .frame
        .layout
        .last_all_rows
        .borrow()
        .iter()
        .cloned()
        .collect();
    assert!(
        live_rows.len() > first_rows.len(),
        "the live row is stitched in after the stored rows"
    );
    let (prefix_stream_a, _) = app.ui.renderer.slots.segments();
    drop(render_text(&app, 80, 24));
    let (prefix_stream_b, _) = app.ui.renderer.slots.segments();
    assert!(
        Arc::ptr_eq(&prefix_stream_a.text, &prefix_stream_b.text),
        "two steady streaming frames share the stored prefix"
    );
}

/// The snapshot is built every frame from the cache shared segments, so it
/// survives the production frame handoff that clears the layout between
/// frames. Rendering through stage_frame and complete_frame, as the terminal
/// writer does, still leaves the same stitched rows available to the next
/// frame selection and copy reads.
#[test]
fn test_snapshot_survives_frame_stage() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::User("staged hello".into()));
    app.sessions.current.transcript.push(bash_call("ls"));
    app.sessions.current.transcript.bump_revision();

    let _screen = render_text_staged(&mut app, 80, 24);
    let first_rows: Vec<(RowRole, String)> = app
        .ui
        .frame
        .layout
        .last_all_rows
        .borrow()
        .iter()
        .cloned()
        .collect();
    assert!(!first_rows.is_empty(), "the staged frame stitched rows");

    let _screen = render_text_staged(&mut app, 80, 24);
    let second_rows: Vec<(RowRole, String)> = app
        .ui
        .frame
        .layout
        .last_all_rows
        .borrow()
        .iter()
        .cloned()
        .collect();
    assert_eq!(
        first_rows, second_rows,
        "a stage cycle that clears the layout still stitches the same rows"
    );
}

/// An edit diff sits directly beneath its summary row with no blank border row
/// above or below, ignores trailing diff newlines and no-newline markers when
/// numbering lines, and separates from the following block by exactly one
/// blank spacer row.
#[test]
fn test_diff_block_single_spacer() {
    let mut app = working_app();
    let body = "Added 1 line, removed 1 line\n@@ -10,1 +10,1 @@\n-old line\n\\ No newline at end of file\n+new line\n\\ No newline at end of file\n";
    app.sessions
        .current
        .transcript
        .push(diff_result("c1", "file.txt", body));
    app.sessions.current.transcript.push(bash_call("echo next"));
    app.sessions.current.transcript.bump_revision();

    let out = render_text(&app, 80, 24);
    let rows: Vec<&str> = out.lines().collect();

    let summary_idx = rows
        .iter()
        .position(|r| r.contains("Added 1 line, removed 1 line"))
        .expect("diff summary rendered");
    let remove_idx = rows
        .iter()
        .position(|r| r.contains("- 10 old line"))
        .expect("removed line rendered at line 10");
    let add_idx = rows
        .iter()
        .position(|r| r.contains("+ 10 new line"))
        .expect("added line rendered at line 10 without marker offset");
    let next_idx = rows
        .iter()
        .position(|r| r.contains("Bash(echo next)"))
        .expect("following block rendered");

    assert_eq!(
        remove_idx,
        summary_idx + 1,
        "no blank row between diff summary and first diff row:\n{out}"
    );
    assert_eq!(
        add_idx,
        remove_idx + 1,
        "no-newline marker must not occupy a numbered row between remove and add:\n{out}"
    );
    assert_eq!(
        next_idx - add_idx - 1,
        1,
        "exactly one blank spacer row between the last diff row and the next block:\n{out}"
    );
    assert!(
        rows[add_idx + 1].trim().is_empty(),
        "the separator row is blank:\n{out}"
    );
}

/// A fetched page arrives with blank lines at both edges. Rendered on screen
/// the result must show its title under the gutter, never the no-output
/// placeholder, and the row above the fold hint must be a content row rather
/// than a blank one.
#[test]
fn test_fetch_result_renders_title() {
    let mut app = working_app();
    let mut result = bash_result();
    if let TranscriptLine::Tool { body, .. } = &mut result {
        body.push_str("\nSearch | arXiv e-print repository\n\nResult 1\nResult 2\nResult 3\n\n");
    }
    app.sessions.current.transcript = vec![TranscriptLine::User("fetch it".into()), result].into();
    let out = render_text(&app, 80, 24);
    assert!(
        !out.contains("(no output)"),
        "a body with content must not render the placeholder:\n{out}"
    );
    let rows: Vec<&str> = out.lines().collect();
    let hint = rows
        .iter()
        .position(|r| r.contains("lines") && r.contains(detect_glyph_set().ellipsis()))
        .expect("fold hint row");
    assert!(hint >= 1, "fold hint must not be the first row:\n{out}");
    assert!(
        !rows[hint - 1].trim().is_empty(),
        "the row above the fold hint must hold content:\n{out}"
    );
    assert!(
        rows.iter()
            .any(|r| r.contains("Search | arXiv e-print repository")),
        "the title must render under the gutter:\n{out}"
    );
}

/// A compaction silences the stream for as long as it runs, but that is work,
/// not a hang: a stale delta clock must not redden the row while it is active.
#[test]
fn test_compacting_suppresses_stall() {
    let stale = Instant::now() - Duration::from_secs(45);
    assert_eq!(
        super::spinner_intensity(false, true, false, Some(stale)),
        0.0
    );
    assert!(super::spinner_intensity(false, false, false, Some(stale)) > 0.0);
}
