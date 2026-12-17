//! The expand chord over the transcript: with no cursor it answers the
//! block the transcript holds latest, and with a cursor the row under it
//! decides. Each block owner is offered the row in turn, and the newest
//! block takes the key when none does.

use super::*;

use crate::records::ToolOutcome;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

/// With no cursor, Ctrl+O expands whichever block the transcript holds
/// latest — here the reasoning summary that arrived after the delegation.
/// A single delegation anywhere used to swallow the key in every case.
#[test]
fn test_ctrl_o_expands_latest() {
    let mut app = working_app();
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
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::ThoughtFor {
            ms: Some(19_000),
            reasoning: Some("a long train of reasoning".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        });
    assert!(app.ui.selection.transcript.anchor.is_none(), "no cursor");
    handle_ctrl_o(&mut app);
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "the later block expands: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
    assert!(
        app.ui.transcript_view.expanded.subagents.is_empty(),
        "the earlier delegation is untouched: {:?}",
        app.ui.transcript_view.expanded.subagents
    );
    handle_ctrl_o(&mut app);
    assert!(
        app.ui.transcript_view.expanded.thinking.is_empty(),
        "the same key collapses what it expanded"
    );
}

/// With no cursor, a completed tool group at the tail answers the chord its
/// summary row advertises. The group rendered the expand marker while the
/// key fell through to a result toggle that changed nothing on screen, so
/// the sign was a promise the key could not keep.
#[test]
fn test_ctrl_o_opens_group() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".into()),
        TranscriptLine::Tool {
            name: "bash".into(),
            tool: "bash".into(),
            status: "printf 'probe-%s' 42".into(),
            invocation: "printf 'probe-%s' 42".into(),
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
            body: "probe-42".into(),
            is_diff: false,
        },
        TranscriptLine::Agent("done".into()),
    ]
    .into();
    let folded = render_text(&app, 80, 24);
    assert!(
        folded.contains(&format!(
            "Ran 1 shell command{}",
            detect_glyph_set().expand_mark()
        )),
        "the group folds to its summary with the hint: {folded}"
    );
    assert!(
        !folded.contains("probe-42"),
        "the output is folded: {folded}"
    );
    assert!(app.ui.selection.transcript.anchor.is_none(), "no cursor");
    handle_ctrl_o(&mut app);
    let opened = render_text(&app, 80, 24);
    assert!(
        opened.contains("probe-42"),
        "the chord opens the rows the hint points at: {opened}"
    );
}

/// A memory-change notice appended after a completed tool group is the block
/// the transcript holds latest, so the chord opens the notice. Offering the
/// groups first left the notice's own hint unanswered: the key expanded a
/// group the user had already scrolled past.
#[test]
fn test_ctrl_o_opens_notice() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".into()),
        TranscriptLine::Tool {
            name: "bash".into(),
            tool: "bash".into(),
            status: "printf 'probe-%s' 42".into(),
            invocation: "printf 'probe-%s' 42".into(),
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
            body: "probe-42".into(),
            is_diff: false,
        },
        TranscriptLine::Agent("done".into()),
        TranscriptLine::System(
            "Memory saved by the agent: 1 change · /memory\ncreated deploy-gate\nscope: project"
                .into(),
        ),
    ]
    .into();
    let folded = render_text(&app, 80, 24);
    assert!(
        folded.contains("Ran 1 shell command"),
        "the group folds: {folded}"
    );
    assert!(
        !folded.contains("scope: project"),
        "the notice folds to its summary: {folded}"
    );
    handle_ctrl_o(&mut app);
    let opened = render_text(&app, 80, 24);
    assert!(
        opened.contains("scope: project"),
        "the chord opens the notice it advertises: {opened}"
    );
    assert!(
        !opened.contains("probe-42"),
        "the older group stays folded: {opened}"
    );
}

/// The notice yields to a group the transcript gained afterwards: the same
/// key keeps meaning the latest block, so a later turn's work outranks a
/// notice from an earlier one.
#[test]
fn test_ctrl_o_follows_newest() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![
        TranscriptLine::User("hi".into()),
        TranscriptLine::System(
            "Memory saved by the agent: 1 change · /memory\nscope: project".into(),
        ),
        TranscriptLine::Tool {
            name: "bash".into(),
            tool: "bash".into(),
            status: "printf 'probe-%s' 42".into(),
            invocation: "printf 'probe-%s' 42".into(),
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
            body: "probe-42".into(),
            is_diff: false,
        },
        TranscriptLine::Agent("done".into()),
    ]
    .into();
    let folded = render_text(&app, 80, 24);
    assert!(
        folded.contains("Memory saved by the agent"),
        "the notice renders as a summary: {folded}"
    );
    handle_ctrl_o(&mut app);
    let opened = render_text(&app, 80, 24);
    assert!(
        opened.contains("probe-42"),
        "the newer group takes the chord: {opened}"
    );
    assert!(
        !opened.contains("scope: project"),
        "the older notice stays folded: {opened}"
    );
}

/// With a cursor, the row under it decides. A reasoning summary the cursor
/// sits on expands even though a delegation follows it in the transcript,
/// which the tail-most rule would otherwise pick.
#[test]
fn test_ctrl_o_follows_cursor() {
    let mut app = working_app();
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::ThoughtFor {
            ms: Some(19_000),
            reasoning: Some("a long train of reasoning".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        });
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
    drop(render_text(&app, 80, 24));
    let ri = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("Thought for"))
        .expect("the reasoning row is on screen");
    let top = app.whole_scroll().top_offset();
    app.ui.selection.transcript.start(0, top + ri);
    handle_ctrl_o(&mut app);
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "the row under the cursor expands"
    );
    assert!(
        app.ui.transcript_view.expanded.subagents.is_empty(),
        "the later delegation stays collapsed"
    );
}

/// The cursor on a result row expands that result even while a checklist is
/// open and a newer reasoning block sits at the tail. Without the early
/// anchor path the checklist or the tail block swallowed the chord and the
/// result under the cursor could not be opened.
#[test]
fn test_result_expands_at_cursor() {
    let mut app = working_app();
    app.sessions.current.todos.items = vec![TodoView {
        content: "write the fix".into(),
        active_form: Some("writing the fix".into()),
        status: TodoStatus::Pending,
    }];
    app.sessions.current.transcript = vec![
        TranscriptLine::Tool {
            name: "result".into(),
            tool: "result".into(),
            status: String::new(),
            invocation: String::new(),
            outcome: ToolOutcome::Success,
            call_id: "r1".into(),
            background_task: None,
            body: "line one\nline two\nline three\nline four\n".into(),
            is_diff: false,
        },
        TranscriptLine::ThoughtFor {
            ms: Some(9_000),
            reasoning: Some("a train of reasoning".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
    ]
    .into();
    drop(render_text(&app, 80, 24));
    let ri = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("line one"))
        .expect("the result row is on screen");
    let top = app.whole_scroll().top_offset();
    app.ui.selection.transcript.start(0, top + ri);
    handle_ctrl_o(&mut app);
    assert!(
        app.ui.transcript_view.expanded.results.contains("r1"),
        "the result under the cursor expands"
    );
    assert!(
        !app.sessions.current.todos.expanded,
        "the checklist did not take the chord"
    );
    assert!(
        app.ui.transcript_view.expanded.thinking.is_empty(),
        "the tail reasoning did not take the chord"
    );
}

/// The checklist answers the shared expand chord. It used to sit behind the
/// tail fallback, which claims the chord whenever any foldable block is on
/// screen — in a real session that is always — so the checklist branch never
/// ran and the list could not be opened at all.
/// A foldable block at the tail takes the chord over the checklist. The
/// checklist is the fallback when no tail block is on screen, not the first
/// claim, so a reasoning summary or a result the user just produced opens
/// while a checklist is open.
#[test]
fn test_tail_beats_checklist() {
    let mut app = working_app();
    app.sessions.current.todos.items = vec![
        TodoView {
            content: "write the fix".into(),
            active_form: Some("writing the fix".into()),
            status: TodoStatus::Pending,
        },
        TodoView {
            content: "run the gate".into(),
            active_form: Some("running the gate".into()),
            status: TodoStatus::Pending,
        },
    ];
    app.sessions
        .current
        .transcript
        .push(TranscriptLine::ThoughtFor {
            ms: Some(9_000),
            reasoning: Some("a train of reasoning".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        });
    assert!(!app.sessions.current.todos.expanded);
    handle_ctrl_o(&mut app);
    assert!(
        !app.sessions.current.todos.expanded,
        "the tail block takes the chord, not the checklist"
    );
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "the tail reasoning expanded"
    );
    handle_ctrl_o(&mut app);
    assert!(
        app.ui.transcript_view.expanded.thinking.is_empty(),
        "and the same chord closes it"
    );
}

/// With no foldable block at the tail, the chord reaches the checklist.
#[test]
fn test_ctrl_o_reaches_checklist() {
    let mut app = working_app();
    app.sessions.current.todos.items = vec![
        TodoView {
            content: "write the fix".into(),
            active_form: Some("writing the fix".into()),
            status: TodoStatus::Pending,
        },
        TodoView {
            content: "run the gate".into(),
            active_form: Some("running the gate".into()),
            status: TodoStatus::Pending,
        },
        TodoView {
            content: "step three".into(),
            active_form: None,
            status: TodoStatus::Pending,
        },
        TodoView {
            content: "step four".into(),
            active_form: None,
            status: TodoStatus::Pending,
        },
    ];
    assert!(!app.sessions.current.todos.expanded);
    handle_ctrl_o(&mut app);
    assert!(
        app.sessions.current.todos.expanded,
        "the chord reaches the checklist with no tail block"
    );
    handle_ctrl_o(&mut app);
    assert!(
        !app.sessions.current.todos.expanded,
        "and the same chord closes it again"
    );
}

/// A checklist with items <= collapsed_max has no hidden rows and must not expand.
#[test]
fn test_ctrl_o_unexpandable() {
    let mut app = working_app();
    app.sessions.current.todos.items = vec![
        TodoView {
            content: "task 1".into(),
            active_form: None,
            status: TodoStatus::Completed,
        },
        TodoView {
            content: "task 2".into(),
            active_form: None,
            status: TodoStatus::Completed,
        },
        TodoView {
            content: "task 3".into(),
            active_form: None,
            status: TodoStatus::InProgress,
        },
    ];
    assert!(!app.sessions.current.todos.expanded);
    handle_ctrl_o(&mut app);
    assert!(
        !app.sessions.current.todos.expanded,
        "a 3-item checklist on a normal terminal is not expandable"
    );
}

/// The chord must work with the cursor on the checklist's own summary row.
/// That row publishes a fold key so a click can open the list, and the chord
/// path read the same key and handed it to the transcript, which stored a fold
/// group nothing owned: the key was consumed, the list stayed shut, and the
/// hint printed on the row was a lie.
#[test]
fn test_ctrl_o_opens_todos() {
    let mut app = working_app();
    app.sessions.current.todos.items = (0..6)
        .map(|i| TodoView {
            content: format!("task {i}"),
            active_form: None,
            status: TodoStatus::Pending,
        })
        .collect();
    drop(render_text(&app, 80, 24));
    let summary = app
        .ui
        .frame
        .layout
        .last_transcript_rows
        .borrow()
        .iter()
        .position(|(_, text)| text.contains("hidden:"))
        .expect("the summary row is on screen");
    app.ui.selection.transcript.anchor = Some((0, summary));
    assert!(!app.sessions.current.todos.expanded);
    handle_ctrl_o(&mut app);
    assert!(
        app.sessions.current.todos.expanded,
        "the chord opens the checklist from its own summary row"
    );
}

/// With no cursor and the transcript parked above the tail, Ctrl+O expands
/// the block the reader can see instead of the newest block below the fold.
#[test]
fn test_ctrl_o_scopes_visible() {
    let mut app = working_app();
    let call = |cid: &str, brief: &str| TranscriptLine::Tool {
        name: "bash".into(),
        tool: "bash".into(),
        status: brief.into(),
        invocation: brief.into(),
        outcome: ToolOutcome::Success,
        call_id: cid.into(),
        background_task: None,
        body: String::new(),
        is_diff: false,
    };
    let result = |cid: &str, body: &str| TranscriptLine::Tool {
        name: "result".into(),
        tool: "result".into(),
        status: String::new(),
        invocation: String::new(),
        outcome: ToolOutcome::Success,
        call_id: cid.into(),
        background_task: None,
        body: body.into(),
        is_diff: false,
    };
    let mut transcript = vec![
        call("c1", "ls"),
        result("c1", "one"),
        call("c2", "pwd"),
        result("c2", "two"),
    ];
    for i in 0..40 {
        transcript.push(TranscriptLine::Agent(format!("filler line {i:02}")));
    }
    transcript.push(TranscriptLine::ThoughtFor {
        ms: Some(5_000),
        reasoning: Some("a long train of reasoning".into()),
        turn_ms: None,
        completed_at_ms: None,
        turn_id: "t1".into(),
    });
    app.sessions.current.transcript = transcript.into();
    let _out = render_text(&app, 80, 24);
    for _ in 0..5 {
        app.scroll_transcript_up();
    }
    let _out = render_text(&app, 80, 24);
    assert!(app.ui.selection.transcript.anchor.is_none(), "no cursor");
    let rows = app.ui.frame.layout.last_transcript_rows.borrow();
    assert!(
        rows.iter().any(|(_, t)| t.contains("shell")),
        "the fold group is visible: {rows:?}"
    );
    assert!(
        !rows.iter().any(|(_, t)| t.contains("Thought for 5s")),
        "the reasoning block sits below the fold"
    );
    drop(rows);
    let key = app
        .active_fold_groups()
        .first()
        .expect("a completed group exists")
        .key
        .clone();
    handle_ctrl_o(&mut app);
    assert!(
        app.ui.transcript_view.expanded.fold_groups.contains(&key),
        "the visible fold group expands: {:?}",
        app.ui.transcript_view.expanded.fold_groups
    );
    assert!(
        app.ui.transcript_view.expanded.thinking.is_empty(),
        "the off-screen reasoning block is untouched"
    );
}

/// A complete task output call row does not claim Ctrl+O at a wide width,
/// so the chord expands the reasoning block above it instead of a row that
/// is already fully visible.
#[test]
fn test_ctrl_o_skips_whole() {
    let mut app = working_app();
    app.sessions.current.transcript = vec![
        TranscriptLine::ThoughtFor {
            ms: Some(2_000),
            reasoning: Some("a long train of reasoning".into()),
            turn_ms: None,
            completed_at_ms: None,
            turn_id: "t1".into(),
        },
        TranscriptLine::Tool {
            name: "Edit".into(),
            tool: "edit".into(),
            status: "00256184".into(),
            invocation: "src/main.rs".into(),
            outcome: ToolOutcome::Success,
            call_id: "t1-call".into(),
            background_task: None,
            body: String::new(),
            is_diff: false,
        },
    ]
    .into();
    let out = render_text(&app, 200, 24);
    assert!(out.contains("Edit(00256184)"), "{out}");
    handle_ctrl_o(&mut app);
    assert!(
        app.ui
            .transcript_view
            .expanded
            .thinking
            .contains(&"t1".into()),
        "the reasoning block expands: {:?}",
        app.ui.transcript_view.expanded.thinking
    );
}
