//! Slash-command routing and rendered command-surface tests.

#![cfg(test)]

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::SlashCommand;
use houyicoder_protocol::llm::EffortLevel;

use crate::command::render::render_trajectory_wire;
use crate::composition;
use crate::evidence::Verdict;
use crate::state::App;
use crate::state::{Pane, Screen, Stage};
use crate::test_harness::dead_session_app;
use crate::test_harness::install_agent_types;
use crate::test_harness::live_app;
use crate::test_harness::wait_for_request;
use crate::test_harness::{live_session, model_caps, model_catalog, model_entry, render_text};
use houyicoder_protocol::frontend::FrontendRequest;
use houyicoder_protocol::frontend::trajectory::TrajectoryEntry;

fn working() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    install_agent_types(&mut app, &[("explore", "fast read-only search")]);
    app
}

fn render(app: &App) -> String {
    render_text(app, 100, 28)
}

#[test]
fn test_palette_inline_filters() {
    let mut app = working();
    let closed = render(&app);
    app.open_palette();
    let open = render(&app);
    println!("--- palette open (inline) ---\n{open}\n--- end ---");
    assert!(open.contains("/ commands"), "palette title missing");
    assert!(open.contains("filter:"), "palette filter line missing");
    // palette is inline: the input placeholder still renders below it.
    assert!(
        open.contains("let's build"),
        "input placeholder should show below palette"
    );
    // the closed render had no palette title
    assert!(!closed.contains("/ commands"));
    // type to filter
    app.palette_push('v');
    app.palette_push('e');
    let filtered = render(&app);
    println!("--- palette filtered 've' ---\n{filtered}\n--- end ---");
    let cmd = app.selected_command().expect("non-empty");
    assert!(cmd.name().contains("ve"));
}

#[test]
fn test_tab_cycle_connected() {
    // Connected Shift+Tab ships a PermissionCycleMode wire verb and must NOT
    // push a system line — the status-bar label is the single source of mode
    // truth, so the chat surface stays clean (the cycle itself lands
    // server-side; the label flips when the PermissionMode reply arrives).
    let mut app = live_app();
    let before = app.sessions.current.transcript.len();
    app.tab_cycle_mode();
    assert_eq!(
        app.sessions.current.transcript.len(),
        before,
        "connected Shift+Tab must not pollute the chat surface"
    );
}

#[test]
fn test_tab_cycle_disconnected() {
    // Disconnected Shift+Tab refuses honestly instead of a silent no-op.
    let mut app = working();
    let before = app.sessions.current.transcript.len();
    app.tab_cycle_mode();
    assert_eq!(
        app.sessions.current.transcript.len(),
        before + 1,
        "disconnected Shift+Tab pushes exactly one report line"
    );
    assert!(render(&app).contains("permission: not connected"));
}

#[test]
fn test_tab_cycles_panes() {
    let mut app = working();
    for p in Pane::CYCLE {
        app.ui.navigation.pane = p;
        let out = render(&app);
        println!("--- pane {p:?} ---\n{out}\n--- end ---");
        // each pane renders without panic; its identity appears somewhere in
        // the render. Transcript is borderless by design (no title label);
        // with an empty transcript the input placeholder carries the hint.
        // The /agents pane heads its list with the capitalized name; the
        // other panes print the label itself.
        if matches!(p, Pane::Transcript) {
            assert!(out.contains("let's build"), "placeholder missing");
        } else {
            let name = match p {
                Pane::Agents => "Agents",
                other => other.label(),
            };
            assert!(out.contains(name), "pane {p:?} label missing");
        }
    }
}

#[test]
fn test_progress_bar_updates() {
    let mut app = working();
    app.run_command(SlashCommand::Spec);
    let out = render(&app);
    println!("--- strip at design ---\n{out}\n--- end ---");
    // progress bar shows the three stages with current/pending marks
    assert!(out.contains("design"), "design stage missing");
    assert!(out.contains("implement"), "implement stage missing");
    assert!(out.contains("verify"), "verify stage missing");
    app.approve_in_pane(); // -> implement
    let out = render(&app);
    println!("--- strip at implement ---\n{out}\n--- end ---");
    // design is now done (check mark), implement is current
    assert!(
        out.contains(detect_glyph_set().gate_open()),
        "done stage should show a check"
    );
}

#[test]
fn test_clear_resets_full_chain() {
    let mut app = working();
    // dirty the state
    app.run_command(SlashCommand::Implement);
    app.approve_in_pane();
    app.run_command(SlashCommand::Clear);
    let out = render(&app);
    println!("--- after /clear ---\n{out}\n--- end ---");
    assert_eq!(app.workflow.stage, Stage::Idle);
    assert_eq!(app.ui.navigation.pane, Pane::Transcript);
    assert!(app.workflow.spec_ctx.step == "idle");
    assert!(
        app.workflow
            .diff
            .sections
            .iter()
            .all(|h| h.approved == Verdict::Pending)
    );
    assert!(
        app.workflow
            .review
            .findings
            .iter()
            .all(|f| f.signoff == Verdict::Pending),
        "findings should reset to pending"
    );
    assert!(
        app.workflow.review.audit_trail.is_empty(),
        "audit trail should clear"
    );
    assert!(out.contains("archived"), "archive system line missing");
    assert_eq!(app.sessions.current.transcript.len(), 1);
}

/// A bare /rewind opens the recorded writes and leaves the stage chain where
/// it is: returning a file to an earlier state is a change the user confirms
/// in the pane, never one a command performs on its own.
#[test]
fn test_rewind_opens_writes() {
    let mut app = working();
    app.run_command(SlashCommand::Spec);
    app.approve_in_pane(); // design -> implement
    let stage = app.workflow.stage;
    app.run_command(SlashCommand::Rewind);
    let out = render(&app);
    println!("--- after /rewind ---\n{out}\n--- end ---");
    assert_eq!(app.workflow.stage, stage, "the stage chain does not move");
    assert_eq!(app.ui.navigation.pane, Pane::Sandbox);
    assert!(
        out.contains("Checkpoints"),
        "the pane opens on the recorded writes:\n{out}"
    );
    assert!(!out.contains("rewound"), "no stage rewind happened:\n{out}");
}

#[test]
fn test_resume_reports_no_store() {
    // Without a session catalog, resume reports that the store is unavailable.
    let mut app = working();
    app.run_command(SlashCommand::Resume);
    let out = render(&app);
    println!("--- after /resume (stub) ---\n{out}\n--- end ---");
    assert!(
        out.contains("resume: not connected"),
        "disconnected /resume reports not connected:\n{out}"
    );
    assert!(
        !app.ui.navigation.resume_picker.open,
        "picker must not open without a catalog"
    );
}

#[test]
fn test_context_shows_visual_usage() {
    let mut app = working();
    app.run_command(SlashCommand::Context);
    // The grid block is ~25 rows; render taller than the default 28 so the
    // inline block is not clipped.
    let out = render_text(&app, 100, 45);
    println!("--- /context ---\n{out}\n--- end ---");
    // The /context grid renders inline as conversation content (not a popup):
    // bold "Context Usage" header, grid+legend side-by-side, drill-down
    // sections, and Suggestions. The legend header and bold title must be
    // present.
    assert!(out.contains("Context Usage"), "context header missing");
    assert!(
        out.contains("Estimated usage by category"),
        "legend header missing"
    );
}

#[test]
fn test_status_shows_runtime_state() {
    let mut app = working();
    app.run_command(SlashCommand::Status);
    let out = render(&app);
    println!("--- /status ---\n{out}\n--- end ---");
    // Status tab identity fields: Model + Session ID. The sandbox and the
    // checklist live on their own surfaces (the status bar and the
    // transcript), so /status does not repeat them; mode + breaker moved to
    // the Config tab, tokens + wall duration to the Usage tab.
    assert!(out.contains("Model:"), "model field missing");
    assert!(out.contains("Session ID:"), "session field missing");
    assert!(out.contains("Auth token:"), "auth token field missing");
    assert!(
        out.contains("Setting sources:"),
        "setting sources field missing"
    );
    assert!(
        !out.contains("sandbox:"),
        "the sandbox has its own surface, not a /status row:\n{out}"
    );
}

#[test]
fn test_model_opens_pane() {
    let mut app = working();
    app.run_command(SlashCommand::Model);
    assert_eq!(app.ui.navigation.pane, Pane::Model, "/model opens the pane");
    // Simulate the ModelInfo reply landing (stub app has no session to fetch).
    app.refresh_model_catalog(model_catalog(vec![model_entry(
        "glm-5.2",
        "Fable",
        model_caps(true, true),
    )]));
    let out = render(&app);
    // Default sentinel row + the catalog row both render.
    assert!(out.contains("Default"), "Default row missing");
    assert!(out.contains("Fable"), "catalog row missing");
}

/// Opening the trajectory pane before any catalog reply asks the host for
/// the catalog once, so the model column and its switch labels can use the
/// short display names instead of shortening raw ids.
#[test]
fn test_trajectory_requests_model_info() {
    let (mut app, events) = live_session();
    assert!(
        app.sessions
            .current
            .capabilities
            .model
            .catalog
            .entries
            .is_empty(),
        "the fixture starts with no catalog"
    );
    app.run_command(SlashCommand::Trajectory);
    assert_eq!(app.ui.navigation.pane, Pane::Trajectory);
    let req = wait_for_request(&events, |p| matches!(p, FrontendRequest::ModelInfo));
    assert_eq!(req.req_id.0, 0, "first request on a fresh session");
}

/// Opening the trajectory pane while a catalog query is already in flight
/// sends no second query; the next unrelated request takes the next id.
#[test]
fn test_trajectory_reuses_pending_catalog() {
    let (mut app, events) = live_session();
    app.run_command(SlashCommand::Model);
    let first = wait_for_request(&events, |p| matches!(p, FrontendRequest::ModelInfo));
    assert_eq!(first.req_id.0, 0);
    app.run_command(SlashCommand::Trajectory);
    app.run_command(SlashCommand::Tools);
    let tools = wait_for_request(&events, |p| matches!(p, FrontendRequest::ToolList));
    assert_eq!(
        tools.req_id.0, 1,
        "no duplicate catalog query took the next request id"
    );
}

/// The Default row's chain seed clamps against the resolved default's own
/// capabilities, not against a catalog entry: when the default model has no
/// row (every catalog that omits it), the pane still shows the level the
/// host would send from the global fallback.
#[test]
fn test_default_row_chain_effort() {
    let mut app = working();
    app.run_command(SlashCommand::Model);
    // The catalog lists no qwen3.7-max row; the global fallback is medium.
    let mut catalog = model_catalog(vec![model_entry(
        "glm-5.2",
        "Fable",
        model_caps(true, false),
    )]);
    catalog.effort_level = Some(EffortLevel::Medium);
    app.refresh_model_catalog(catalog);
    app.ui.model.row = 0;
    app.reseed_model_draft();
    assert_eq!(
        app.ui.model.effort,
        Some(EffortLevel::Medium),
        "the Default row shows the fallback level the host would send"
    );
}

/// A persisted level above the levels the focused model accepts clamps in
/// the pane too: the draft shows what would run, never a level the host
/// would drop on send.
#[test]
fn test_model_clamps_persisted_effort() {
    let mut app = working();
    app.run_command(SlashCommand::Model);
    let mut entry = model_entry("qwen3.7-max", "Max", model_caps(true, false));
    entry.effort = Some(EffortLevel::XHigh);
    let mut catalog = model_catalog(vec![entry]);
    catalog.applied.id = "qwen3.7-max".into();
    app.refresh_model_catalog(catalog);
    app.reseed_model_draft();
    // The chain seed for the focused row clamps XHigh to the model's top.
    let shown = app.ui.model.effort;
    assert_ne!(
        shown,
        Some(EffortLevel::XHigh),
        "the pane never shows xhigh on a model without it"
    );
}

/// An empty catalog renders the empty-state guidance, with no rows to pick
/// from (a Default row would resolve to the same missing resolution chain).
#[test]
fn test_model_empty_catalog_guide() {
    let mut app = working();
    app.run_command(SlashCommand::Model);
    let out = render(&app);
    assert!(out.contains("no catalog configured"), "guide: {out}");
}

/// /sandbox opens the sandbox tab. With no connection the host never
/// answers, and the pane says so rather than drawing a boundary it did not
/// measure.
#[test]
fn test_sandbox_opens_sandbox_tab() {
    let mut app = working();
    app.run_command(SlashCommand::Sandbox);
    let out = render(&app);
    println!("--- /sandbox ---\n{out}\n--- end ---");
    assert!(out.contains("[Sandbox]"), "sandbox tab missing: {out}");
    assert!(
        out.contains("Checkpoints"),
        "the second tab is offered: {out}"
    );
    assert!(
        out.contains("has not answered"),
        "an unanswered read is stated: {out}"
    );
}

#[test]
fn test_utility_panes_switch() {
    let mut app = working();
    app.run_command(SlashCommand::Graph);
    let g = render(&app);
    println!("--- /graph ---\n{g}\n--- end ---");
    assert_eq!(app.ui.navigation.pane, Pane::Graph);
    assert!(g.contains("impact set"), "graph content missing");
    app.run_command(SlashCommand::Memory);
    let m = render(&app);
    println!("--- /memory ---\n{m}\n--- end ---");
    assert_eq!(app.ui.navigation.pane, Pane::Memory);
    assert!(m.contains("build-gate"), "memory content missing");
    app.run_command(SlashCommand::Agents);
    let a = render(&app);
    println!("--- /agents ---\n{a}\n--- end ---");
    assert_eq!(app.ui.navigation.pane, Pane::Agents);
    assert!(a.contains("explore"), "agents directory content missing");
}

#[test]
fn test_compact_honest_and_preserves() {
    let mut app = working();
    // Grow the transcript so a fake trim would have something to drop.
    for _ in 0..10 {
        app.system_line("a long line of transcript history");
    }
    let before = app.sessions.current.transcript.len();
    app.run_command(SlashCommand::Compact);
    let out = render(&app);
    println!("--- /compact ---\n{out}\n--- end ---");
    // Without a server, compact adds one diagnostic and preserves the transcript.
    assert!(
        out.contains("compact: not connected"),
        "honest disconnected message missing: {out}"
    );
    assert_eq!(
        app.sessions.current.transcript.len(),
        before + 1,
        "compact must not drain prior lines (only its own system line is added)"
    );
}

#[test]
fn test_help_text_visible() {
    let mut app = working();
    app.run_command(SlashCommand::ReleaseNotes);
    let r = render(&app);
    println!("--- /release-notes ---\n{r}\n--- end ---");
    assert!(r.contains("what's new"), "release notes missing");
    app.run_command(SlashCommand::Help);
    let h = render(&app);
    println!("--- /help ---\n{h}\n--- end ---");
    assert!(h.contains("Show available commands"), "help missing");
    // /tips is TUI-local (not in SlashCommand); submit via input
    app.ui.input.editor.set("/tips".to_string());
    app.submit_input();
    let t = render(&app);
    println!("--- /tips ---\n{t}\n--- end ---");
    assert!(t.contains("tips"), "tips missing");
}

#[test]
fn test_misc_commands_visible() {
    let mut app = working();
    app.run_command(SlashCommand::Worktree);
    let w = render(&app);
    println!("--- /worktree ---\n{w}\n--- end ---");
    assert!(w.contains("worktrees"), "worktree list missing");
    app.run_command(SlashCommand::Skills);
    let s = render(&app);
    println!("--- /skills ---\n{s}\n--- end ---");
    assert!(
        s.contains("skills discovered"),
        "skills pane content missing"
    );
    app.run_command(SlashCommand::Replay);
    let rp = render(&app);
    println!("--- /replay ---\n{rp}\n--- end ---");
    assert!(app.workflow.replaying, "replaying flag not set");
    assert!(rp.contains("replay"), "replay indicator missing");
}

#[test]
fn test_login_console_exit_commands() {
    let mut app = working();
    app.run_command(SlashCommand::Login);
    assert_eq!(app.ui.navigation.screen, Screen::Login);
    app.ui.navigation.screen = Screen::Working;
    app.run_command(SlashCommand::Console);
    assert_eq!(app.ui.navigation.screen, Screen::Console);
    app.ui.navigation.screen = Screen::Working;
    app.run_command(SlashCommand::Exit);
    assert!(app.ui.quit, "/exit should quit");
}

/// /trajectory renders the audit log: one row per event with kind / ts /
/// id / prev_hash. The first event has no predecessor (prev:—); each later row
/// carries the short hash linking it into the chain. Pure-fn test on canned
/// wire entries — the chain order is covered in the session crate.
#[test]
fn test_trajectory_renders_chain() {
    let e1 = TrajectoryEntry {
        kind: "user".into(),
        ts: 100,
        event_id: "01HEVENT1".into(),
        prev_hash: None,
        duration_ms: None,
        usage: None,
    };
    let e2 = TrajectoryEntry {
        kind: "assistant".into(),
        ts: 200,
        event_id: "01HEVENT2".into(),
        prev_hash: Some("abababab".into()),
        duration_ms: None,
        usage: None,
    };
    let out = render_trajectory_wire(&[e1, e2], &[]);
    assert!(out.starts_with("trajectory: 2 events"), "{out}");
    assert!(out.contains("user"), "{out}");
    assert!(out.contains("assistant"), "{out}");
    assert!(
        out.contains("prev:—"),
        "first event shows no predecessor: {out}"
    );
    assert!(
        out.contains("prev:abababab"),
        "second event shows its hash link: {out}"
    );
}

#[test]
fn test_compact_connection_lost() {
    // A dead driver refuses the compact: no in-progress line is pushed.
    let mut app = dead_session_app();
    let before = app.sessions.current.transcript.len();
    app.run_command(SlashCommand::Compact);
    let out = render(&app);
    assert!(
        out.contains("compact: connection lost"),
        "send failure reports connection lost:\n{out}"
    );
    assert_eq!(
        app.sessions.current.transcript.len(),
        before + 1,
        "only the refusal line is added"
    );
}
