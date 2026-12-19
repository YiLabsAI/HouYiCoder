use super::*;

use houyicoder_protocol::frontend::model::{AppliedModel, SpeedMode};
use houyicoder_protocol::frontend::status::StatusSnapshot;
use houyicoder_protocol::frontend::tasks::{
    BackgroundTaskId, BackgroundTaskSnapshot, BackgroundTaskStatus,
};
use houyicoder_protocol::llm::{EffortLevel, Usage};
use ratatui::{Terminal, backend::TestBackend};

use crate::agent_message::fleet::FleetEntry;
use crate::composition::app;
use crate::state::App;
use crate::state::Screen;
use crate::test_harness::{live_app, render_text};
use crate::transcript::records::SubagentOutcome;
use houyicoder_protocol::envelope::RequestId;
use std::time::Instant;

/// The status bar carries a running shell command and the key that stops it,
/// and drops both as soon as the command answers.
#[test]
fn test_status_bar_shows_shell() {
    let mut app = live_app();
    let quiet = render_text(&app, 100, 24);
    assert!(
        !quiet.contains("shell running"),
        "no command runs at startup: {quiet}"
    );
    app.sessions.current.shell.begin(RequestId(1));
    let running = render_text(&app, 100, 24);
    assert!(
        running.contains("shell running \u{b7} Ctrl+C cancel"),
        "the row names the command and the key that stops it: {running}"
    );
    app.sessions.current.shell.begin_cancel();
    let stopping = render_text(&app, 100, 24);
    assert!(
        stopping.contains("shell stopping"),
        "a pending stop reads as one: {stopping}"
    );
    assert!(app.sessions.current.shell.complete(RequestId(1)));
    let cleared = render_text(&app, 100, 24);
    assert!(
        !cleared.contains("shell running") && !cleared.contains("shell stopping"),
        "the row clears itself when the command ends: {cleared}"
    );
}

#[test]
fn test_tiny_mark_two_spans() {
    assert_eq!(logo::tiny().len(), 2);
}

fn fleet_app(n: usize, granted: u16) -> App {
    let mut app = app();
    for i in 0..n {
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
    app.ui.frame.layout.fleet_granted.set(granted);
    app
}

/// The hint follows what the strip can honor: rows visible -> per-row
/// keys; summary -> the pane; strip dropped -> the pane, tersely. Empty
/// fleet -> no hint at all, so nothing lingers after the grace window
/// drops the entries.
#[test]
fn test_agents_hint_ladder() {
    assert_eq!(agents_hint(&fleet_app(0, 0)), None);
    assert_eq!(
        agents_hint(&fleet_app(2, 2)).unwrap(),
        format!("2 agents · Shift+{} select", key_text(KeyLabel::UpDown))
    );
    assert_eq!(
        agents_hint(&fleet_app(1, 1)).unwrap(),
        format!("1 agent · Shift+{} select", key_text(KeyLabel::UpDown)),
        "a single agent on one row is a real row, not a summary"
    );
    assert_eq!(agents_hint(&fleet_app(3, 1)).unwrap(), "3 agents · /agents");
    assert_eq!(agents_hint(&fleet_app(3, 0)).unwrap(), "3 agents · /agents");
}

/// With the strip holding the keyboard the hint names the action keys for the
/// highlighted child instead of how to reach the strip. A child with an inline
/// waiter offers both actions; a detached child offers only the stop key.
#[test]
fn test_agents_hint_offers_actions() {
    let mut app = fleet_app(1, 1);
    app.ui.fleet.focus(0);
    app.sessions.current.capabilities.fleet.entries[0].foreground = true;
    assert_eq!(
        agents_hint(&app).unwrap(),
        "1 agent · b background · s stop"
    );
    app.sessions.current.capabilities.fleet.entries[0].foreground = false;
    assert_eq!(agents_hint(&app).unwrap(), "1 agent · s stop");
}

/// The draw publishes the footer budget's grant, so the hint describes
/// the strip the frame actually rendered. The ladder above pokes the
/// value directly, which cannot catch a draw that stopped writing it.
#[test]
fn test_hint_follows_drawn_grant() {
    // Seeded with the strip dropped; only the draw can raise it. The
    // hint needs the connected agent bar, so this is the connected
    // working screen rather than the bare fixture.
    let mut app = live_app();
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
    app.ui.frame.layout.fleet_granted.set(0);

    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("2 agents \u{b7} Shift+"),
        "two live children on drawn rows advertise the per-row keys:\n{out}"
    );
}

/// A completed child still in the grace window is excluded from the
/// hint count — the strip keeps the row briefly so the user sees the
/// result, but the status bar must not call a finished delegation live.
#[test]
fn test_agents_hint_excludes_completed() {
    let mut app = fleet_app(2, 2);
    let done = FleetEntry {
        agent_id: "done".into(),
        subagent_type: "explore".into(),
        description: String::new(),
        turn: 1,
        tokens: 10,
        tool_uses: 0,
        last_activity: None,
        outcome: Some(SubagentOutcome::Finished),
        completed_at: Some(Instant::now()),
        started_at: None,
        backend: None,
        foreground: false,
    };
    app.sessions.current.capabilities.fleet.entries.push(done);
    let hint = agents_hint(&app).unwrap();
    assert!(hint.contains("2 agents"), "completed excluded: {hint}");
    assert!(!hint.contains("3 agent"), "no false live count: {hint}");
}

/// The status bar carries how many background commands still run and the key
/// that opens the pane, and drops both once the last one ends: a finished
/// task keeps its output in the pane but has nothing left to manage.
#[test]
fn test_status_bar_shows_tasks() {
    let mut app = live_app();
    let quiet = render_text(&app, 100, 24);
    assert!(
        !quiet.contains("background task"),
        "nothing runs at startup: {quiet}"
    );
    let tasks = &mut app.sessions.current.capabilities.tasks;
    tasks.record(BackgroundTaskSnapshot {
        id: BackgroundTaskId(1),
        status: BackgroundTaskStatus::Running,
        command: "cargo build".into(),
        elapsed_ms: 4_000,
        exit_code: None,
    });
    tasks.record(BackgroundTaskSnapshot {
        id: BackgroundTaskId(2),
        status: BackgroundTaskStatus::Finished,
        command: "npm test".into(),
        elapsed_ms: 9_000,
        exit_code: Some(0),
    });
    let out = render_text(&app, 100, 24);
    assert!(
        out.contains("1 background task \u{00b7} /tasks"),
        "the count covers running tasks and names the command: {out}"
    );
    let tasks = &mut app.sessions.current.capabilities.tasks;
    tasks.record(BackgroundTaskSnapshot {
        id: BackgroundTaskId(1),
        status: BackgroundTaskStatus::Finished,
        command: "cargo build".into(),
        elapsed_ms: 20_000,
        exit_code: Some(0),
    });
    let cleared = render_text(&app, 100, 24);
    assert!(
        !cleared.contains("background task"),
        "the row clears once nothing runs: {cleared}"
    );
}

/// At a narrow width the live task count survives while the model id and the
/// agents hint drop whole: the footer budget drops identity before the
/// actionable signal.
#[test]
fn test_task_count_survives_narrow() {
    let mut app = live_app();
    app.sessions.current.capabilities.model.catalog.applied.id =
        "claude-opus-5-5-with-a-long-name".into();
    app.sessions
        .current
        .capabilities
        .fleet
        .entries
        .push(FleetEntry {
            agent_id: "c0".into(),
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
    app.sessions
        .current
        .capabilities
        .tasks
        .record(BackgroundTaskSnapshot {
            id: BackgroundTaskId(1),
            status: BackgroundTaskStatus::Running,
            command: "cargo build".into(),
            elapsed_ms: 4_000,
            exit_code: None,
        });
    let out = render_text(&app, 45, 24);
    assert!(
        out.contains("1 background task"),
        "the live count stays at a narrow width: {out}"
    );
    assert!(
        !out.contains("claude-opus"),
        "the model segment drops whole instead of clipping a half word: {out}"
    );
}

/// The permission mode outranks the model name: when only one fits, the mode
/// segment stays whole and the model drops whole.
#[test]
fn test_mode_outranks_model() {
    let mut app = live_app();
    app.sessions.current.capabilities.model.catalog.applied.id =
        "claude-opus-5-5-with-a-long-name".into();
    let out = render_text(&app, 45, 24);
    assert!(out.contains("auto mode on"), "{out}");
    assert!(
        out.contains("(Shift+Tab)"),
        "the whole mode segment survives: {out}"
    );
    assert!(
        !out.contains("claude"),
        "no fragment of the dropped model remains: {out}"
    );
}

/// The open breaker warning outranks the live task hint when only one fits.
#[test]
fn test_breaker_outranks_task_hint() {
    let mut app = live_app();
    app.sessions.current.capabilities.status.status_cache = Some(StatusSnapshot {
        breaker_state: Some("Open".into()),
        ..Default::default()
    });
    app.sessions
        .current
        .capabilities
        .tasks
        .record(BackgroundTaskSnapshot {
            id: BackgroundTaskId(1),
            status: BackgroundTaskStatus::Running,
            command: "cargo build".into(),
            elapsed_ms: 4_000,
            exit_code: None,
        });
    let out = render_text(&app, 30, 24);
    assert!(out.contains("breaker Open"), "{out}");
    assert!(
        !out.contains("background task"),
        "the task hint yields to the open warning: {out}"
    );
}

/// A wide model id is measured in display columns, so it drops whole rather
/// than leaving a partial glyph run beside the mode.
#[test]
fn test_mode_outranks_cjk_model() {
    let mut app = live_app();
    app.sessions.current.capabilities.model.catalog.applied.id = "模型名称非常长".into();
    let out = render_text(&app, 34, 24);
    assert!(out.contains("auto mode on"), "{out}");
    assert!(!out.contains("模"), "the wide model id drops whole: {out}");
}

/// A bar too narrow for any single segment renders empty rather than a
/// clipped word or a panic.
#[test]
fn test_tiny_bar_drops_all() {
    let mut app = live_app();
    app.sessions.current.capabilities.model.catalog.applied.id = "test-model".into();
    let backend = TestBackend::new(5, 1);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
        .unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        text.trim().is_empty(),
        "every segment drops whole when none fits: {text}"
    );
}

/// With the context gauge in the row, the left side drops whole when the
/// gauge leaves no room for a phrase.
#[test]
fn test_gauge_drops_left_segments() {
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.applied.id = "test-model".into();
    app.sessions.current.capabilities.status.status_cache = Some(StatusSnapshot {
        model: "test-model".into(),
        context_used_tokens: Some(180_000),
        context_window: 200_000,
        ..Default::default()
    });
    let backend = TestBackend::new(44, 3);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
        .unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("/compact"), "the gauge renders: {text}");
    assert!(
        !text.contains("auto mode") && !text.contains("test-model"),
        "the left side drops whole beside the gauge: {text}"
    );
}

/// A gauge label wider than the bar itself renders without a panic and
/// without a clipped left phrase.
#[test]
fn test_gauge_wider_than_bar() {
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.applied.id = "test-model".into();
    app.sessions.current.capabilities.status.status_cache = Some(StatusSnapshot {
        model: "test-model".into(),
        context_used_tokens: Some(180_000),
        context_window: 200_000,
        ..Default::default()
    });
    let backend = TestBackend::new(10, 3);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
        .unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(
        !text.contains("auto mode") && !text.contains("test-model"),
        "no left phrase is clipped into the gauge slot: {text}"
    );
}

#[test]
fn test_gauge_label_hint() {
    let snap = |used: Option<u32>, budget: u32, window: u32, auto: bool| StatusSnapshot {
        context_used_tokens: used,
        context_window: window,
        context_budget_tokens: budget,
        auto_compact_enabled: auto,
        ..StatusSnapshot::default()
    };
    // Comfortable headroom: the used share of the model window, no /compact
    // hint. The compaction budget does not shrink the denominator.
    let calm = context_gauge(&snap(Some(142_800), 320_000, 1_000_000, true)).expect("gauge label");
    assert!(calm.0.contains("14% context used"), "{}", calm.0);
    assert!(!calm.0.contains("/compact"), "{}", calm.0);
    assert_eq!(calm.1.fg, Some(Color::DarkGray));
    // With automatic compaction on, the yellow band starts at 85 percent of
    // the economy threshold (220k): 187k tokens.
    let warn = context_gauge(&snap(Some(186_999), 320_000, 1_000_000, true)).expect("gauge label");
    assert_eq!(warn.1.fg, Some(Color::DarkGray));
    let edge = context_gauge(&snap(Some(187_000), 320_000, 1_000_000, true)).expect("gauge label");
    assert!(edge.0.contains("19% context used"), "{}", edge.0);
    assert_eq!(edge.1.fg, Some(Color::Yellow));
    // The red band starts at 95 percent of the force threshold (320k): 304k.
    let warm = context_gauge(&snap(Some(303_999), 320_000, 1_000_000, true)).expect("gauge label");
    assert_eq!(warm.1.fg, Some(Color::Yellow));
    let hot = context_gauge(&snap(Some(304_000), 320_000, 1_000_000, true)).expect("gauge label");
    assert!(hot.0.contains("30% used"), "{}", hot.0);
    assert!(hot.0.contains("/compact"), "{}", hot.0);
    assert_eq!(hot.1.fg, Some(Color::Red));
    assert!(hot.1.add_modifier.contains(Modifier::BOLD));
    // A small window halves into the same economy and force threshold, so
    // the automatic bands land at 85 and 95 thousand tokens.
    let small_warn =
        context_gauge(&snap(Some(85_000), 100_000, 200_000, true)).expect("gauge label");
    assert_eq!(small_warn.1.fg, Some(Color::Yellow));
    let small_hot =
        context_gauge(&snap(Some(95_000), 100_000, 200_000, true)).expect("gauge label");
    assert_eq!(small_hot.1.fg, Some(Color::Red));
    // With automatic compaction off, the bands are 75 and 90 percent of the
    // window.
    let manual_edge =
        context_gauge(&snap(Some(750_000), 320_000, 1_000_000, false)).expect("gauge label");
    assert!(
        manual_edge.0.contains("75% context used"),
        "{}",
        manual_edge.0
    );
    assert_eq!(manual_edge.1.fg, Some(Color::Yellow));
    let manual_below =
        context_gauge(&snap(Some(749_999), 320_000, 1_000_000, false)).expect("gauge label");
    assert_eq!(manual_below.1.fg, Some(Color::DarkGray));
    let manual_hot =
        context_gauge(&snap(Some(900_000), 320_000, 1_000_000, false)).expect("gauge label");
    assert!(
        manual_hot.0.contains("90% used · /compact"),
        "{}",
        manual_hot.0
    );
    assert_eq!(manual_hot.1.fg, Some(Color::Red));
    // Over-window use clamps to 100 like the context view.
    let over =
        context_gauge(&snap(Some(1_200_000), 320_000, 1_000_000, true)).expect("gauge label");
    assert!(over.0.contains("100% used"), "{}", over.0);
    assert_eq!(over.1.fg, Some(Color::Red));
    // No figure hides the gauge; a zero window falls back to the budget.
    assert!(context_gauge(&snap(None, 320_000, 1_000_000, true)).is_none());
    let fallback = context_gauge(&snap(Some(160_000), 320_000, 0, true)).expect("budget fallback");
    assert!(fallback.0.contains("50%"), "{}", fallback.0);
    assert_eq!(fallback.1.fg, Some(Color::Red));
}

/// The gauge's color bands reach the rendered cells, not only the style
/// value: the right-aligned gauge cell carries the band color on screen.
#[test]
fn test_gauge_renders_band_color() {
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.applied.id = "test-model".into();
    let mut draw = |used: u32, auto: bool| -> Color {
        app.sessions.current.capabilities.status.status_cache = Some(StatusSnapshot {
            model: "test-model".into(),
            context_used_tokens: Some(used),
            context_window: 1_000_000,
            context_budget_tokens: 320_000,
            auto_compact_enabled: auto,
            ..StatusSnapshot::default()
        });
        let backend = TestBackend::new(80, 1);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
            .unwrap();
        let buf = term.backend().buffer();
        buf.cell((79, 0)).expect("gauge cell").style().fg.unwrap()
    };
    assert_eq!(draw(100_000, true), Color::DarkGray);
    assert_eq!(draw(187_000, true), Color::Yellow);
    assert_eq!(draw(304_000, true), Color::Red);
    assert_eq!(draw(750_000, false), Color::Yellow);
    assert_eq!(draw(900_000, false), Color::Red);
}

#[test]
fn test_progress_str_contains_all() {
    let app = app();
    let s = progress_str(&app);
    assert!(s.contains("design"), "got [{s}]");
    assert!(s.contains("implement"), "got [{s}]");
    assert!(s.contains("verify"), "got [{s}]");
}

#[test]
fn test_for_stage_maps_focus() {
    assert_eq!(
        ViewportMode::for_stage(Stage::Implementing),
        ViewportMode::Focus
    );
    assert_eq!(ViewportMode::for_stage(Stage::Verify), ViewportMode::Focus);
    assert_eq!(ViewportMode::for_stage(Stage::Idle), ViewportMode::Working);
    assert_eq!(
        ViewportMode::for_stage(Stage::Design),
        ViewportMode::Working
    );
    assert_eq!(ViewportMode::for_stage(Stage::Done), ViewportMode::Working);
}

/// The status bar shows the active model id so the user knows which
/// model the next request uses. Effort lives in the /model pane and the
/// Config status tab, not duplicated on the bar.
#[test]
fn test_bar_shows_model_id() {
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.applied = AppliedModel {
        id: "qwen3.7-max".into(),
        effort: Some(EffortLevel::High),
        speed: SpeedMode::Standard,
    };
    let backend = TestBackend::new(80, 3);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
        .unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(text.contains("qwen3.7-max"), "model id shown: {text}");

    // No effort parameter sent -> the whole segment goes.
    app.sessions
        .current
        .capabilities
        .model
        .catalog
        .applied
        .effort = None;
    let backend = TestBackend::new(80, 3);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
        .unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(!text.contains("effort"), "no effort segment: {text}");
    assert!(text.contains("qwen3.7-max"), "model id still shown: {text}");
}

#[test]
fn test_bar_drops_token_noise() {
    // A run reported usage (in + out + cache read). The bar must not
    // surface token arrows or a cache pct: that is noise /context and
    // /trajectory already carry. This exercises the post-run snapshot
    // the pre-run render test never reaches, so the noise path stays
    // guarded against re-introduction.
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.applied.id = "test-model".into();
    app.sessions.current.capabilities.status.status_cache = Some(StatusSnapshot {
        model: "test-model".into(),
        breaker_state: None,
        cumulative_usage: Usage {
            input_tokens: 16100,
            output_tokens: 4200,
            cache_read_input_tokens: 12000,
            ..Default::default()
        },
        last_input_tokens: 16100,
        context_used_tokens: Some(16100),
        context_window: 200_000,
        ..Default::default()
    });
    let backend = TestBackend::new(80, 3);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
        .unwrap();
    let text: String = term
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|c| c.symbol())
        .collect();
    for noise in ["↑", "↓", "cache ", "16.1k", "4.2k"] {
        assert!(
            !text.contains(noise),
            "token noise {noise:?} leaked into bar: {text}"
        );
    }
    // The model + context gauge (the kept reads) still appear.
    assert!(text.contains("test-model"), "model id shown: {text}");
    assert!(
        text.contains("context") || text.contains("%"),
        "context gauge missing: {text}"
    );
}

#[test]
fn test_bar_gauge_needs_measurement() {
    // Before a turn has assembled a context there is no occupancy to
    // report. The gauge stays hidden rather than claiming the window is
    // a known amount full.
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.applied.id = "test-model".into();
    for width in [64, 80] {
        let backend = TestBackend::new(width, 3);
        let mut term = Terminal::new(backend).unwrap();
        for (used, expected) in [
            (None, None),
            (Some(0), Some("0% context used")),
            (Some(16000), Some("8% context used")),
            (Some(180000), Some("90% used · /compact")),
            (None, None),
        ] {
            app.sessions.current.capabilities.status.status_cache = Some(StatusSnapshot {
                model: "test-model".into(),
                context_used_tokens: used,
                context_window: 200_000,
                ..Default::default()
            });
            term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
                .unwrap();
            let text: String = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(text.contains("test-model"), "model id shown: {text}");
            match expected {
                Some(label) => assert!(text.contains(label), "{label}: {text}"),
                None => {
                    assert!(!text.contains("context"), "unmeasured: {text}");
                    assert!(!text.contains('%'), "unmeasured: {text}");
                    assert!(!text.contains("/compact"), "unmeasured: {text}");
                }
            }
        }
    }
}
