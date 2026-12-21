//! Integration tests for the permission mode loop: the Shift+Tab cycle and
//! the /permissions rule manager. These drive the real App command path (no
//! runner needed — /permissions is a TUI-local command that works regardless
//! of wiring; mode switching is Shift+Tab, covered here at the state layer +
//! by the PTY ui_mode binary at the real-terminal layer).

#![cfg(test)]

use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use houyicoder_platform::desktop::glyphs::{detect_glyph_set, detect_mode_marks};
use houyicoder_protocol::acp_wire::{
    APPROVAL_NO_LABEL, APPROVAL_YES_LABEL, PermissionOption, PermissionOptionKind,
    format_remember_label,
};
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::extension::ENTITLEMENT_TOOL;
use houyicoder_protocol::frontend::permission::{PermissionEffect, PermissionMode};
use houyicoder_protocol::frontend::run::ApprovalScope;

use crate::agent_message::{ServerEvent, ServerResponse, SessionMessage};
use crate::composition;
use crate::keys::{approval_scope, handle_working};
use crate::pending_prompt::PendingPrompt;
use crate::records::{Approval, TranscriptLine};
use crate::state::PermissionTab;
use crate::state::{App, Pane, PermissionInput, Screen};
use crate::test_harness::{dead_session_app, render_buffer, render_text};
use crate::test_harness::{live_app, server_app};
use houyicoder_protocol::frontend::SlashCommand;
use houyicoder_protocol::frontend::permission::RuleDestination;
use ratatui::style::Color;

fn app() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Transcript;
    app
}

#[test]
fn test_reasoning_no_live_block() {
    // Live reasoning streams into live_reasoning_text but does NOT render a
    // ∴ Thinking block during the turn — the thinking indicator is the
    // spinner row's verb (live reasoning is not
    // echoed as a block; the ∴ block is default-hidden, verbose only).
    // Echoing live reasoning each frame was a self-invented surplus that
    // surfaced a ctrl+o hint on every interaction.
    let mut app = app();
    app.start_run_for_test(0);
    app.handle_agent_message(SessionMessage::Event(ServerEvent::ReasoningDelta {
        text: "pondering deeply".into(),
    }));
    assert_eq!(
        app.run_progress()
            .expect("active run")
            .live_reasoning_text
            .as_str(),
        "pondering deeply"
    );
    assert!(app.run_progress().expect("active run").live_active);
    let text = render_text(&app, 80, 24);
    assert!(
        !text.contains("∴ Thinking"),
        "no live ∴ Thinking block during the turn:\n{text}"
    );
    assert!(
        !text.contains("pondering"),
        "live reasoning content must not echo into the transcript:\n{text}"
    );
}

fn run(app: &mut App, cmd: &str) {
    app.ui.input.editor.set(cmd.to_string());
    app.submit_input();
}

fn last_system(app: &App) -> String {
    app.sessions
        .current
        .transcript
        .iter()
        .rev()
        .find_map(|l| match l {
            TranscriptLine::System(s) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

#[test]
fn test_permission_view_shows_mode() {
    let mut app = app();
    run(&mut app, "/permissions view");
    let out = last_system(&app);
    assert!(out.contains("mode: auto"), "{out}");
    assert!(out.contains("rules:"), "{out}");
    assert!(out.contains("verdicts:"), "{out}");
}

#[test]
fn test_permission_bad_effect_rejected() {
    let mut app = app();
    run(&mut app, "/permissions add bash bogus");
    assert!(last_system(&app).contains("permission:"));
    assert_eq!(
        app.sessions
            .current
            .capabilities
            .permission
            .rules_cache
            .len(),
        0
    );
}

#[test]
fn test_status_bar_renders_mode() {
    // A connected app shows the mode label in the agent status bar. Render and
    // confirm the current mode label lands in the bottom status line.
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.capabilities.permission.mode_cache = Some(PermissionMode::Auto);
    let text = render_text(&app, 100, 28);
    assert!(
        text.contains("auto mode on"),
        "status bar should show the mode label, got:\n{text}"
    );
}

#[test]
fn test_status_bar_renders_manual() {
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.capabilities.permission.mode_cache = Some(PermissionMode::Manual);
    let (_, manual_mark) = detect_mode_marks();
    let expected = format!("{manual_mark} manual mode on");
    let text = render_text(&app, 100, 28);
    assert!(
        text.contains(&expected),
        "status bar should show the manual label, got:\n{text}"
    );
    let buf = render_buffer(&app, 100, 28);
    let bottom_y = 27;
    let has_sage = (0..100).any(|x| {
        buf.cell((x, bottom_y))
            .is_some_and(|c| c.style().fg == Some(Color::Rgb(72, 150, 140)))
    });
    let has_blue = (0..100).any(|x| {
        buf.cell((x, bottom_y))
            .is_some_and(|c| c.style().fg == Some(Color::Blue))
    });
    assert!(has_sage, "manual mode uses muted sage teal");
    assert!(!has_blue, "manual mode never uses electric blue");
}

#[test]
fn test_approval_popup_no_placeholder() {
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: "{\"command\":\"ls\"}".into(),
            reason: "agent wants to run this tool".into(),
            selected: 0,
            call_id: "c1".into(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let text = render_text(&app, 80, 24);
    // Inline prompt renders the real tool call (no placeholder); the proceed
    // question and Esc hint are present.
    assert!(
        text.contains("Bash command"),
        "tool header missing:\n{text}"
    );
    assert!(
        !text.contains("(placeholder)"),
        "placeholder still in prompt:\n{text}"
    );
    assert!(
        text.contains("Run this command?"),
        "question missing:\n{text}"
    );
    assert!(text.contains("Esc cancel"), "Esc hint missing:\n{text}");
}

#[test]
fn test_approval_r_binds_reject() {
    // Safety: the hint says r=reject. Pressing r must focus No
    // (internal index 1), not fall through and leave selected=0
    // (approve) — else r+Enter silently approves. The internal index
    // is fixed: 0=Yes, 1=No, 2=Yes-don't-ask. No is always 1
    // regardless of card layout.
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: "{\"command\":\"rm -rf /\"}".into(),
            reason: "dangerous".into(),
            selected: 0,
            call_id: "c1".into(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let key = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
    // handle_working dispatches to handle_approval when approval is set.
    handle_working(&mut app, key);
    assert_eq!(
        app.approval().expect("approval").selected,
        1,
        "r must focus No (internal index 1)"
    );
}

/// On a two-option entitlement card, 'r' must select No (index 1).
#[test]
fn test_entitlement_r_rejects() {
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        entitlement_approval(),
    ));
    let key = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
    handle_working(&mut app, key);
    assert_eq!(
        app.approval().expect("approval").selected,
        1,
        "r must focus No (index 1 on a two-option card)"
    );
}

/// An entitlement card carries no option that declares a lifetime; answering
/// it yes persists the service grant, so the derived scope is the workspace.
#[test]
fn test_entitlement_yes_persists_grant() {
    let approval = entitlement_approval();
    assert_eq!(approval_scope(&approval), ApprovalScope::Workspace);
}

fn entitlement_approval() -> Approval {
    Approval {
        tool: ENTITLEMENT_TOOL.into(),
        args: r#"{"skill":"ego-browser","origin":"user","services":["x.y.z"]}"#.into(),
        reason: "deny-log discovery".into(),
        selected: 0,
        call_id: "c1".into(),
        options: Vec::new(),
        ..Default::default()
    }
}

/// A card carrying the three options the server offers when it can install a
/// durable scope. The remember row names that scope.
fn scoped_approval() -> Approval {
    Approval {
        tool: "bash".into(),
        args: r#"{"command":"npm test"}"#.into(),
        reason: "this command reaches the network".into(),
        selected: 0,
        call_id: "c1".into(),
        options: vec![
            PermissionOption {
                option_id: "allow_once".into(),
                name: APPROVAL_YES_LABEL.into(),
                kind: PermissionOptionKind::AllowOnce,
                scope: None,
                meta: None,
            },
            PermissionOption {
                option_id: "allow_always".into(),
                name: format_remember_label("npm test", ApprovalScope::Session),
                kind: PermissionOptionKind::AllowAlways,
                scope: Some(ApprovalScope::Session),
                meta: None,
            },
            PermissionOption {
                option_id: "reject_once".into(),
                name: APPROVAL_NO_LABEL.into(),
                kind: PermissionOptionKind::RejectOnce,
                scope: None,
                meta: None,
            },
        ],
        ..Default::default()
    }
}

fn approval_app(approval: Approval) -> App {
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(RequestId(0), approval));
    app
}

/// An expired countdown fires the auto-approve: the card resolves as a
/// Yes-once and clears, with no connection needed to clear the prompt.
#[test]
fn test_auto_approve_tick_fires() {
    let mut a = Approval {
        tool: "bash".into(),
        args: "cat > /tmp/x".into(),
        reason: "r".into(),
        source: None,
        validator: Some("compound_command".into()),
        delegation: None,
        containment_note: None,
        selected: 0,
        expanded: false,
        call_id: "c1".into(),
        options: Vec::new(),
        ..Default::default()
    };
    a.auto_approve_at = Some(Instant::now() - Duration::from_secs(1));
    let mut app = approval_app(a);
    let fired = app.tick_auto_approve(Instant::now());
    assert!(fired, "an expired countdown fires the auto-approve");
    assert!(app.approval().is_none(), "the card cleared after firing");
}

fn press(app: &mut App, c: char) {
    handle_working(app, KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
}

/// The card prints Yes, don't-ask, No as rows 1, 2, 3 while the record keeps
/// the focus index 0, 2, 1. The first Yes is a one-shot verdict: the durable
/// scope the server named belongs to the second Yes alone.
#[test]
fn test_first_yes_selects_once() {
    let mut app = approval_app(scoped_approval());
    press(&mut app, '1');
    let a = app.approval().expect("approval");
    assert_eq!(a.selected, 0, "1 focuses Yes");
    assert_eq!(
        approval_scope(a),
        ApprovalScope::Once,
        "the first Yes covers the call under review only"
    );
    let text = render_text(&app, 100, 32);
    assert!(
        text.contains(&format!("{}1. Yes", detect_glyph_set().picker_cursor())),
        "Yes is the focused row:\n{text}"
    );
    assert!(
        text.contains("2. Yes, and don't ask again for npm test (this session)"),
        "the durable row names the scope the server would install:\n{text}"
    );
}

/// The second Yes is the durable verdict: it carries the lifetime the server
/// named, and it is the row the user sees focused.
#[test]
fn test_second_yes_keeps_scope() {
    let mut app = approval_app(scoped_approval());
    press(&mut app, '2');
    let a = app.approval().expect("approval");
    assert_eq!(a.selected, 2, "2 focuses the durable verdict, not No");
    assert_eq!(approval_scope(a), ApprovalScope::Session);
    let text = render_text(&app, 100, 32);
    assert!(
        text.contains(&format!(
            "{}2. Yes, and don't ask again for npm test (this session)",
            detect_glyph_set().picker_cursor()
        )),
        "the durable row is the focused one:\n{text}"
    );
    assert!(text.contains("3. No"), "No keeps row 3:\n{text}");
}

/// When the server can install no durable scope, the card offers two rows and
/// the second key means No. There is no hidden durable verdict to reach.
#[test]
fn test_two_option_second_rejects() {
    let mut approval = scoped_approval();
    approval
        .options
        .retain(|o| o.kind != PermissionOptionKind::AllowAlways);
    let mut app = approval_app(approval);
    press(&mut app, '2');
    let a = app.approval().expect("approval");
    assert_eq!(a.selected, 1, "the second row is No");
    assert_eq!(
        approval_scope(a),
        ApprovalScope::Once,
        "no durable scope can be sent"
    );
    let text = render_text(&app, 100, 32);
    assert!(
        text.contains(&format!("{}2. No", detect_glyph_set().picker_cursor())),
        "No is the focused row:\n{text}"
    );
    assert!(
        !text.contains("don't ask again"),
        "no remember row on this card:\n{text}"
    );
    press(&mut app, '3');
    assert_eq!(
        app.approval().expect("approval").selected,
        1,
        "3 stays on No instead of reaching a hidden choice"
    );
}

/// Page keys move the expanded argument window and leave the option cursor
/// where the user put them. The rendered card follows the window, reports the
/// visible span, and stops changing once the last page is on screen.
#[test]
fn test_page_keys_scroll_args() {
    let lines: Vec<String> = (0..60).map(|i| format!("echo step-{i}")).collect();
    let mut approval = scoped_approval();
    approval.args = serde_json::json!({ "command": lines.join("\n") }).to_string();
    approval.expanded = true;
    let mut app = approval_app(approval);
    press(&mut app, '2');
    let initial = render_text(&app, 100, 40);
    assert!(initial.contains("echo step-0"), "{initial}");
    assert!(initial.contains("PgUp/PgDn scroll"), "{initial}");

    let page_down = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
    let page_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
    handle_working(&mut app, page_down);
    let scrolled = app.approval().expect("approval").scroll_offset;
    assert!(scrolled > 0, "PageDown moves the argument window");
    assert_eq!(
        app.approval().expect("approval").selected,
        2,
        "PageDown never moves the option cursor"
    );
    let after_down = render_text(&app, 100, 40);
    assert!(
        after_down.contains(&format!("echo step-{scrolled}")),
        "the rendered window starts at the new offset: {after_down}"
    );
    assert!(
        !after_down.contains("echo step-0"),
        "the rows above the window leave the card: {after_down}"
    );
    assert!(
        after_down.contains(&format!("{}2. Yes", detect_glyph_set().picker_cursor())),
        "the focused option is unchanged and still visible: {after_down}"
    );
    assert!(
        after_down.contains("PgUp/PgDn scroll"),
        "the status row remains: {after_down}"
    );
    assert_ne!(after_down, initial, "the screen moved with the offset");

    for _ in 0..12 {
        handle_working(&mut app, page_down);
    }
    let end_offset = app.approval().expect("approval").scroll_offset;
    let at_end = render_text(&app, 100, 40);
    handle_working(&mut app, page_down);
    assert_eq!(
        app.approval().expect("approval").scroll_offset,
        end_offset,
        "PageDown at the last page is a no-op"
    );
    assert_eq!(
        render_text(&app, 100, 40),
        at_end,
        "the last page stays on screen unchanged"
    );

    for _ in 0..12 {
        handle_working(&mut app, page_up);
    }
    assert_eq!(
        app.approval().expect("approval").scroll_offset,
        0,
        "PageUp reaches the head"
    );
    let at_head = render_text(&app, 100, 40);
    handle_working(&mut app, page_up);
    assert_eq!(
        render_text(&app, 100, 40),
        at_head,
        "PageUp at the head is a no-op"
    );
    assert_eq!(
        app.approval().expect("approval").selected,
        2,
        "neither page key moves the option cursor"
    );

    app.approval_mut().expect("approval").expanded = false;
    app.approval_mut().expect("approval").scroll_offset = 3;
    handle_working(&mut app, page_down);
    assert_eq!(
        app.approval().expect("approval").scroll_offset,
        3,
        "page keys never scroll a collapsed card"
    );
}

#[test]
fn test_git_toggle_disconnected() {
    // Disconnected, /permissions git off|on reports not connected and leaves
    // the cached toggle untouched: the server is the authority, and the
    // change never reached it.
    let mut app = app();
    assert!(
        app.sessions
            .current
            .capabilities
            .permission
            .ask_before_git_enabled,
        "default on"
    );
    app.ui.input.editor.set("/permissions git off".to_string());
    app.submit_input();
    assert!(
        app.sessions
            .current
            .capabilities
            .permission
            .ask_before_git_enabled,
        "disconnected toggle must not flip the cached state"
    );
    assert!(
        last_system(&app).contains("permission: not connected"),
        "disconnected toggle reports not connected: {}",
        last_system(&app)
    );
}

#[test]
fn test_git_show_disconnected() {
    // Disconnected, /permissions git reports not connected: the cached value
    // may be stale and a refresh cannot ship, so no state line is pushed.
    let mut app = app();
    app.ui.input.editor.set("/permissions git".to_string());
    app.submit_input();
    assert!(
        last_system(&app).contains("permission: not connected"),
        "disconnected show reports not connected: {}",
        last_system(&app)
    );
    assert!(
        !app.sessions.current.transcript.iter().any(
            |l| matches!(l, TranscriptLine::System(s) if s.contains("ask before git operations:"))
        ),
        "no cached-state line is shown while disconnected"
    );
}

#[test]
fn test_mode_cycle_disconnected() {
    // Disconnected Shift+Tab reports not connected and leaves the mode cache
    // untouched: the server owns the mode.
    let mut app = app();
    app.tab_cycle_mode();
    assert!(
        last_system(&app).contains("permission: not connected"),
        "disconnected mode cycle reports not connected: {}",
        last_system(&app)
    );
}

#[test]
fn test_git_ops_updates_cache() {
    // The server's PermissionAskBeforeGit reply refreshes the cache so the
    // /permissions view reflects the gate's authoritative state.
    let mut app = app();
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(4),
        response: ServerResponse::PermissionAskBeforeGit { enabled: false },
    });
    assert!(
        !app.sessions
            .current
            .capabilities
            .permission
            .ask_before_git_enabled
    );
    app.handle_agent_message(SessionMessage::Response {
        request: RequestId(5),
        response: ServerResponse::PermissionAskBeforeGit { enabled: true },
    });
    assert!(
        app.sessions
            .current
            .capabilities
            .permission
            .ask_before_git_enabled
    );
}

#[test]
fn test_permission_pane_esc_exits() {
    // Bare /permissions opens the interactive pane; Esc exits back to the
    // transcript.
    let mut app = app();
    app.ui.input.editor.set("/permissions".to_string());
    app.submit_input();
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Permission,
        "bare /permissions opens the pane"
    );
    // Esc exits back to the transcript.
    handle_working(
        &mut app,
        KeyEvent {
            code: KeyCode::Esc,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        },
    );
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Transcript,
        "Esc exits the permission pane"
    );
}

#[test]
fn test_open_no_transcript_hint() {
    // Opening the pane is a view switch, not a turn that needs an in-stream
    // acknowledgment. The pane owns its own footer hint, so /permissions must
    // not echo a "rule manager ..." system line into the transcript.
    let mut app = app();
    app.ui.input.editor.set("/permissions".to_string());
    app.submit_input();
    assert_eq!(app.ui.navigation.pane, Pane::Permission);
    let systems: Vec<String> = app
        .sessions
        .current
        .transcript
        .iter()
        .rev()
        .filter_map(|l| match l {
            TranscriptLine::System(s) => Some(s.clone()),
            _ => None,
        })
        .take(2)
        .collect();
    assert!(
        !systems.iter().any(|s| s.contains("rule manager")),
        "pane open must not echo a system hint line: {systems:?}"
    );
}

#[test]
fn test_permission_pane_renders_tabs() {
    // The pane shows the five tab labels with the active one bracketed, plus the
    // footer hint. Active tab defaults to Allow.
    let mut app = app();
    app.ui.navigation.pane = Pane::Permission;
    let text = render_text(&app, 120, 24);
    assert!(text.contains("Allow"), "tab header lists Allow");
    assert!(text.contains("Ask"), "tab header lists Ask");
    assert!(text.contains("Deny"), "tab header lists Deny");
    assert!(
        text.contains("Recently denied"),
        "tab header lists Recently denied"
    );
    assert!(text.contains("Workspace"), "tab header lists Workspace");
    assert!(text.contains("[Allow]"), "active tab is bracketed");
    assert!(
        text.contains("Esc close"),
        "rule-tab footer shows the close hint: {text}"
    );
    assert_eq!(app.ui.panes.permission_pane.tab, PermissionTab::Allow);
}

#[test]
fn test_pane_tab_cycle_wraps() {
    // Right cycles Allow -> Ask -> Deny -> Workspace -> Recently denied -> Allow.
    // Tab order is denials-first, workspace-last.
    let mut app = app();
    app.ui.navigation.pane = Pane::Permission;
    let key = |code: KeyCode| KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    };
    handle_working(&mut app, key(KeyCode::Right));
    assert_eq!(app.ui.panes.permission_pane.tab, PermissionTab::Ask);
    handle_working(&mut app, key(KeyCode::Right));
    assert_eq!(app.ui.panes.permission_pane.tab, PermissionTab::Deny);
    handle_working(&mut app, key(KeyCode::Right));
    assert_eq!(app.ui.panes.permission_pane.tab, PermissionTab::Workspace);
    handle_working(&mut app, key(KeyCode::Right));
    assert_eq!(app.ui.panes.permission_pane.tab, PermissionTab::Recent);
    handle_working(&mut app, key(KeyCode::Right));
    assert_eq!(
        app.ui.panes.permission_pane.tab,
        PermissionTab::Allow,
        "wraps to Allow"
    );
    // Left goes the other way: Allow -> Recently denied.
    handle_working(&mut app, key(KeyCode::Left));
    assert_eq!(app.ui.panes.permission_pane.tab, PermissionTab::Recent);
    handle_working(&mut app, key(KeyCode::Tab));
    assert_eq!(app.ui.panes.permission_pane.tab, PermissionTab::Allow);
}

#[test]
fn test_permission_ignores_unknown_key() {
    // A non-nav key in the permission pane falls through (no state change) so
    // the rest of the working keyset can handle it.
    let mut app = app();
    app.ui.navigation.pane = Pane::Permission;
    let before_tab = app.ui.panes.permission_pane.tab;
    let before_cursor = app.ui.panes.permission_pane.cursor;
    handle_working(
        &mut app,
        KeyEvent {
            code: KeyCode::Char('z'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        },
    );
    assert_eq!(app.ui.navigation.pane, Pane::Permission, "pane unchanged");
    assert_eq!(
        app.ui.panes.permission_pane.tab, before_tab,
        "tab unchanged"
    );
    assert_eq!(
        app.ui.panes.permission_pane.cursor, before_cursor,
        "cursor unchanged"
    );
}

#[test]
fn test_permission_slash_blocked_browsing() {
    // When the permission pane is open in browsing mode (no Add/AddDir
    // sub-mode active), the input box is hidden and all input keys are
    // swallowed — including '/'. The user must Esc close the pane first,
    // then '/' to open the palette. This matches the other panes (Model,
    // Status, Memory, etc.) — a uniform pane-input rule.
    let mut app = app();
    app.ui.navigation.pane = Pane::Permission;
    app.ui.panes.permission_pane.input = PermissionInput::None;
    handle_working(&mut app, key_press(KeyCode::Char('/')));
    assert_eq!(
        app.ui.panes.permission_pane.input,
        PermissionInput::None,
        "'/' must not enter the search sub-mode"
    );
    assert!(
        !app.ui.navigation.palette.open,
        "'/' swallowed in browse mode, no palette behind pane"
    );
}

fn key_press(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

#[test]
fn test_permission_add_prompt_renders() {
    // Stub app (no runner) renders the pane; the Add sub-mode shows its prompt.
    let mut app = app();
    app.ui.navigation.pane = Pane::Permission;
    app.ui.panes.permission_pane.input = PermissionInput::Add;
    let text = render_text(&app, 100, 28);
    assert!(text.contains("add:"), "Add prompt renders: {text}");
    app.ui.panes.permission_pane.input = PermissionInput::Remove {
        idx: 0,
        confirm: false,
    };
    let text = render_text(&app, 100, 28);
    assert!(
        text.contains("remove this rule"),
        "Remove prompt renders: {text}"
    );
    app.ui.panes.permission_pane.input = PermissionInput::Search;
    let text = render_text(&app, 100, 28);
    assert!(
        text.contains("Search"),
        "SearchBox renders with the placeholder: {text}"
    );
}

#[test]
fn test_permission_add_bad_effect() {
    // A bad effect surfaces the parse error as a system line, not a crash,
    // and leaves the sub-mode.
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Permission;
    handle_working(&mut app, key_press(KeyCode::Char('a')));
    for c in "bash bodge".chars() {
        handle_working(&mut app, key_press(KeyCode::Char(c)));
    }
    handle_working(&mut app, key_press(KeyCode::Enter));
    assert_eq!(app.ui.panes.permission_pane.input, PermissionInput::None);
    let out = last_system(&app);
    assert!(out.contains("unknown effect"), "error surfaced: {out}");
}

#[test]
fn test_permission_palette_opens_pane() {
    // /permissions is a palette command (SlashCommand::Permission), and
    // running it opens the interactive pane.
    assert!(
        SlashCommand::ALL.contains(&SlashCommand::Permission),
        "Permission is in the palette"
    );
    assert_eq!(
        SlashCommand::parse("/permissions"),
        Some(SlashCommand::Permission)
    );
    assert_eq!(SlashCommand::Permission.name(), "/permissions");
    let mut app = app();
    app.run_command(SlashCommand::Permission);
    assert_eq!(
        app.ui.navigation.pane,
        Pane::Permission,
        "run_command opens the pane"
    );
}

#[test]
fn test_permissions_pane_renders_connected() {
    // In agent-chat mode (a connected session) the main area is the
    // transcript for most panes, but /permissions takes over the main area,
    // so the tab header and rule list render, not the chat stream. Guards
    // the draw_main pane routing.
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Permission;
    let text = render_text(&app, 100, 28);
    assert!(
        text.contains("Allow"),
        "tab header renders in connected mode: {text}"
    );
    assert!(text.contains("Recent"), "Recent tab renders: {text}");
}

#[test]
fn test_git_toggle_connection_lost() {
    // A dead driver refuses the toggle: the cached state never moves and the
    // refusal names the lost connection (no fake success).
    let mut app = dead_session_app();
    assert!(
        app.sessions
            .current
            .capabilities
            .permission
            .ask_before_git_enabled,
        "default on"
    );
    app.ui.input.editor.set("/permissions git off".to_string());
    app.submit_input();
    assert!(
        app.sessions
            .current
            .capabilities
            .permission
            .ask_before_git_enabled,
        "a failed send must not flip the cached state"
    );
    assert!(
        last_system(&app).contains("permission: connection lost"),
        "send failure reports connection lost: {}",
        last_system(&app)
    );
}

#[test]
fn test_git_show_connection_lost() {
    // A dead driver refuses the refresh, so no cached state line is shown.
    let mut app = dead_session_app();
    app.ui.input.editor.set("/permissions git".to_string());
    app.submit_input();
    assert!(
        last_system(&app).contains("permission: connection lost"),
        "send failure reports connection lost: {}",
        last_system(&app)
    );
}

#[test]
fn test_permission_workspace_add_flow() {
    // 'a' on the Workspace tab enters AddDir; typing fills the input box;
    // Enter ships the path. The request is not an outcome, so nothing is
    // written to the transcript here: the line that names the directory is
    // produced when the host answers with the new list.
    let mut app = live_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Permission;
    app.ui.panes.permission_pane.tab = PermissionTab::Workspace;
    handle_working(&mut app, key_press(KeyCode::Char('a')));
    assert_eq!(
        app.ui.panes.permission_pane.input,
        PermissionInput::AddDir,
        "'a' on Workspace enters AddDir"
    );
    for c in "/tmp/extra".chars() {
        handle_working(&mut app, key_press(KeyCode::Char(c)));
    }
    assert_eq!(app.ui.input.editor.value(), "/tmp/extra");
    handle_working(&mut app, key_press(KeyCode::Enter));
    assert_eq!(
        app.ui.panes.permission_pane.input,
        PermissionInput::None,
        "AddDir Enter clears the sub-mode"
    );
    // The failure to ship is the connected app's own business; what must
    // never appear is a line claiming the directory was added when only the
    // request went out.
    assert!(
        !last_system(&app).contains("added writable directory"),
        "no completion is claimed before the host answers"
    );
}

#[test]
fn test_permission_workspace_remove_flow() {
    // 'd' on a Workspace cursor dir enters RemoveDir (No preselected); Right
    // moves to Yes; Enter ships the removal. Stub app → no request id → system
    // line; the sub-mode clears. Covers the Remove directory confirm flow.
    let mut app = app();
    app.ui.navigation.pane = Pane::Permission;
    app.ui.panes.permission_pane.tab = PermissionTab::Workspace;
    app.sessions.current.capabilities.permission.dirs_cache = vec!["/tmp/extra".into()];
    handle_working(&mut app, key_press(KeyCode::Char('d')));
    assert!(
        matches!(
            app.ui.panes.permission_pane.input,
            PermissionInput::RemoveDir { confirm: false, .. }
        ),
        "'d' on a dir enters RemoveDir (No preselected)"
    );
    handle_working(&mut app, key_press(KeyCode::Right));
    handle_working(&mut app, key_press(KeyCode::Enter));
    assert_eq!(
        app.ui.panes.permission_pane.input,
        PermissionInput::None,
        "RemoveDir Enter clears the sub-mode"
    );
    // Esc path: 'd' then Esc cancels without shipping.
    app.sessions.current.capabilities.permission.dirs_cache = vec!["/tmp/extra".into()];
    handle_working(&mut app, key_press(KeyCode::Char('d')));
    handle_working(&mut app, key_press(KeyCode::Esc));
    assert_eq!(
        app.ui.panes.permission_pane.input,
        PermissionInput::None,
        "Esc cancels RemoveDir"
    );
    assert!(
        !app.sessions
            .current
            .capabilities
            .permission
            .dirs_cache
            .is_empty(),
        "Esc does not remove the dir locally (server is the authority)"
    );
}

/// Pump the driver until the rules cache length changes (the add/del replies
/// ship a fresh rule set), or the wait times out.
fn pump_rules(app: &mut App) {
    let mark = app
        .sessions
        .current
        .capabilities
        .permission
        .rules_cache
        .len();
    for _ in 0..200 {
        app.poll_agent();
        if app
            .sessions
            .current
            .capabilities
            .permission
            .rules_cache
            .len()
            != mark
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn test_permission_rule_add_list() {
    // /permissions add/list/del are wire verbs now (server authority). Drive
    // them on a connected app + pump the driver between commands so the server's
    // PermissionRulesResult replies land in rules_cache before the next read.
    let mut app = server_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Transcript;
    run(&mut app, "/permissions add bash allow");
    assert!(last_system(&app).contains("added"));
    pump_rules(&mut app);
    run(&mut app, "/permissions list");
    assert!(last_system(&app).contains("bash"));
    assert!(last_system(&app).contains("allow"));
    run(&mut app, "/permissions del 0");
    assert!(last_system(&app).contains("removed"));
    pump_rules(&mut app);
    run(&mut app, "/permissions list");
    assert!(last_system(&app).contains("no rules"));
}

#[test]
fn test_permission_add_submode_flow() {
    // a enters Add, typing fills the input, Enter parses + ships the rule,
    // sub-mode clears. (In connected mode the pane does not render; asserts state.)
    let mut app = server_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Permission;
    handle_working(&mut app, key_press(KeyCode::Char('a')));
    assert_eq!(app.ui.panes.permission_pane.input, PermissionInput::Add);
    for c in "bash npm:allow".chars() {
        handle_working(&mut app, key_press(KeyCode::Char(c)));
    }
    assert_eq!(app.ui.input.editor.value(), "bash npm:allow");
    handle_working(&mut app, key_press(KeyCode::Enter));
    // Enter on the spec advances to the destination pick (default project),
    // not a ship — the Add flow is two steps now.
    assert!(
        matches!(
            app.ui.panes.permission_pane.input,
            PermissionInput::AddDestination {
                destination: RuleDestination::Project,
                ..
            }
        ),
        "Add spec Enter advances to destination pick: {:?}",
        app.ui.panes.permission_pane.input
    );
    handle_working(&mut app, key_press(KeyCode::Enter));
    assert_eq!(
        app.ui.panes.permission_pane.input,
        PermissionInput::None,
        "destination Enter ships + clears sub-mode"
    );
    assert!(app.ui.input.editor.is_empty(), "input cleared after submit");
    pump_rules(&mut app);
    let added = app
        .sessions
        .current
        .capabilities
        .permission
        .rules_cache
        .iter()
        .any(|r| r.action == "bash" && matches!(r.effect, PermissionEffect::Allow));
    assert!(
        added,
        "rule landed in cache: {:?}",
        app.sessions.current.capabilities.permission.rules_cache
    );
}

#[test]
fn test_permission_remove_submode_deletes() {
    // 'd' on a focused rule enters Remove (No preselected); Right moves to
    // Yes, Enter ships the removal. Covers the Remove confirm + the ptr-eq
    // index resolution.
    let mut app = server_app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Permission;
    run(&mut app, "/permissions add bash allow");
    pump_rules(&mut app);
    assert!(
        !app.sessions
            .current
            .capabilities
            .permission
            .rules_cache
            .is_empty()
    );
    // Cursor sits on the only rule; 'd' enters Remove (No preselected).
    handle_working(&mut app, key_press(KeyCode::Char('d')));
    assert!(matches!(
        app.ui.panes.permission_pane.input,
        PermissionInput::Remove { confirm: false, .. }
    ));
    // Right moves to Yes; Enter confirms + ships.
    handle_working(&mut app, key_press(KeyCode::Right));
    assert!(matches!(
        app.ui.panes.permission_pane.input,
        PermissionInput::Remove { confirm: true, .. }
    ));
    handle_working(&mut app, key_press(KeyCode::Enter));
    assert_eq!(
        app.ui.panes.permission_pane.input,
        PermissionInput::None,
        "Remove Enter clears sub-mode"
    );
    pump_rules(&mut app);
    assert!(
        app.sessions
            .current
            .capabilities
            .permission
            .rules_cache
            .is_empty(),
        "rule removed: {:?}",
        app.sessions.current.capabilities.permission.rules_cache
    );
}
