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
        context_budget_tokens: 160_000,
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

#[derive(Clone, Copy)]
enum GaugeMode {
    Auto,
    Manual,
}

impl GaugeMode {
    fn enabled(self) -> bool {
        matches!(self, Self::Auto)
    }
}

#[derive(Clone, Copy)]
enum GaugeWeight {
    Plain,
    Bold,
}

impl GaugeWeight {
    fn bold(self) -> bool {
        matches!(self, Self::Bold)
    }
}

fn gauge_snapshot(used: Option<u32>, budget: u32, window: u32, mode: GaugeMode) -> StatusSnapshot {
    StatusSnapshot {
        context_used_tokens: used,
        context_window: window,
        context_budget_tokens: budget,
        auto_compact_enabled: mode.enabled(),
        ..StatusSnapshot::default()
    }
}

fn assert_gauge(snap: StatusSnapshot, label: &str, fg: Color, weight: GaugeWeight) {
    let (text, style) = context_gauge(&snap).expect("gauge label");
    assert_eq!(text, label);
    assert_eq!(style.fg, Some(fg));
    assert_eq!(style.add_modifier.contains(Modifier::BOLD), weight.bold());
}

/// Automatic compaction on: yellow warns at 85 percent of the economy
/// threshold and the gauge never turns red or advertises /compact.
fn assert_gauge_auto_bands() {
    // 1M window: 85 percent of the 220k economy threshold is 187k.
    assert_gauge(
        gauge_snapshot(Some(142_800), 320_000, 1_000_000, GaugeMode::Auto),
        " 14% context used ",
        Color::DarkGray,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(186_999), 320_000, 1_000_000, GaugeMode::Auto),
        " 19% context used ",
        Color::DarkGray,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(187_000), 320_000, 1_000_000, GaugeMode::Auto),
        " 19% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(315_000), 320_000, 1_000_000, GaugeMode::Auto),
        " 32% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(1_200_000), 320_000, 1_000_000, GaugeMode::Auto),
        " 100% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    // 200k window: the 120k economy threshold puts yellow at 102k.
    assert_gauge(
        gauge_snapshot(Some(101_999), 160_000, 200_000, GaugeMode::Auto),
        " 51% context used ",
        Color::DarkGray,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(102_000), 160_000, 200_000, GaugeMode::Auto),
        " 51% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(150_000), 160_000, 200_000, GaugeMode::Auto),
        " 75% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(190_000), 160_000, 200_000, GaugeMode::Auto),
        " 95% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert!(
        context_gauge(&gauge_snapshot(
            Some(315_000),
            320_000,
            1_000_000,
            GaugeMode::Auto
        ))
        .expect("gauge label")
        .0
        .contains("32% context used"),
        "automatic compaction keeps the base copy"
    );
}

/// Automatic compaction off: yellow at 80 percent and bold red with the
/// /compact hint at 95 percent of the safety ceiling, displayed against the
/// physical window.
fn assert_gauge_manual_bands() {
    // 1M window with a 320k safety ceiling: yellow at 256k, red at 304k.
    assert_gauge(
        gauge_snapshot(Some(255_999), 320_000, 1_000_000, GaugeMode::Manual),
        " 26% context used ",
        Color::DarkGray,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(256_000), 320_000, 1_000_000, GaugeMode::Manual),
        " 26% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(303_999), 320_000, 1_000_000, GaugeMode::Manual),
        " 30% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(304_000), 320_000, 1_000_000, GaugeMode::Manual),
        " 30% used · /compact ",
        Color::Red,
        GaugeWeight::Bold,
    );
    // 200k window with a 160k safety ceiling: yellow at 128k, red at 152k.
    assert_gauge(
        gauge_snapshot(Some(127_999), 160_000, 200_000, GaugeMode::Manual),
        " 64% context used ",
        Color::DarkGray,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(128_000), 160_000, 200_000, GaugeMode::Manual),
        " 64% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(151_999), 160_000, 200_000, GaugeMode::Manual),
        " 76% context used ",
        Color::Yellow,
        GaugeWeight::Plain,
    );
    assert_gauge(
        gauge_snapshot(Some(152_000), 160_000, 200_000, GaugeMode::Manual),
        " 76% used · /compact ",
        Color::Red,
        GaugeWeight::Bold,
    );
}

#[test]
fn test_gauge_label_hint() {
    assert_gauge_auto_bands();
    assert_gauge_manual_bands();
    // No figure hides the gauge; a zero window falls back to the budget.
    assert!(context_gauge(&gauge_snapshot(None, 320_000, 1_000_000, GaugeMode::Auto)).is_none());
    assert_gauge(
        gauge_snapshot(Some(160_000), 320_000, 0, GaugeMode::Auto),
        " 50% context used ",
        Color::DarkGray,
        GaugeWeight::Plain,
    );
}

/// The gauge's labels and color bands reach the rendered cells for both
/// window sizes and both automatic-compaction states.
#[test]
fn test_gauge_renders_band_color() {
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.applied.id = "test-model".into();
    let mut draw =
        |used: u32, budget: u32, window: u32, mode: GaugeMode| -> (String, Color, bool) {
            app.sessions.current.capabilities.status.status_cache = Some(StatusSnapshot {
                model: "test-model".into(),
                context_used_tokens: Some(used),
                context_window: window,
                context_budget_tokens: budget,
                auto_compact_enabled: mode.enabled(),
                ..StatusSnapshot::default()
            });
            let backend = TestBackend::new(80, 1);
            let mut term = Terminal::new(backend).unwrap();
            term.draw(|f| draw_agent_status_bar(f, f.area(), &app))
                .unwrap();
            let buf = term.backend().buffer();
            let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
            let style = buf.cell((79, 0)).expect("gauge cell").style();
            let bold = style.add_modifier.contains(Modifier::BOLD);
            (text, style.fg.unwrap(), bold)
        };

    // 1M window, automatic compaction on: yellow from 187k, never red.
    let (text, fg, bold) = draw(100_000, 320_000, 1_000_000, GaugeMode::Auto);
    assert!(text.contains(" 10% context used "), "{text}");
    assert_eq!(fg, Color::DarkGray);
    assert!(!bold);
    let (text, fg, bold) = draw(187_000, 320_000, 1_000_000, GaugeMode::Auto);
    assert!(text.contains(" 19% context used "), "{text}");
    assert_eq!(fg, Color::Yellow);
    assert!(!bold);
    let (text, fg, bold) = draw(315_000, 320_000, 1_000_000, GaugeMode::Auto);
    assert!(text.contains(" 32% context used "), "{text}");
    assert!(!text.contains("/compact"), "{text}");
    assert_eq!(fg, Color::Yellow);
    assert!(!bold);

    // 200k window, automatic compaction on: yellow from 102k, no red band.
    let (text, fg, bold) = draw(102_000, 160_000, 200_000, GaugeMode::Auto);
    assert!(text.contains(" 51% context used "), "{text}");
    assert!(!text.contains("/compact"), "{text}");
    assert_eq!(fg, Color::Yellow);
    assert!(!bold);

    // 1M window, automatic compaction off: yellow at 256k, red at 304k.
    let (text, fg, bold) = draw(256_000, 320_000, 1_000_000, GaugeMode::Manual);
    assert!(text.contains(" 26% context used "), "{text}");
    assert_eq!(fg, Color::Yellow);
    assert!(!bold);
    let (text, fg, bold) = draw(304_000, 320_000, 1_000_000, GaugeMode::Manual);
    assert!(text.contains(" 30% used · /compact "), "{text}");
    assert_eq!(fg, Color::Red);
    assert!(bold);

    // 200k window, automatic compaction off: yellow at 128k, red at 152k.
    let (text, fg, bold) = draw(128_000, 160_000, 200_000, GaugeMode::Manual);
    assert!(text.contains(" 64% context used "), "{text}");
    assert_eq!(fg, Color::Yellow);
    assert!(!bold);
    let (text, fg, bold) = draw(152_000, 160_000, 200_000, GaugeMode::Manual);
    assert!(text.contains(" 76% used · /compact "), "{text}");
    assert_eq!(fg, Color::Red);
    assert!(bold);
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
            (Some(180000), Some("90% context used")),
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
