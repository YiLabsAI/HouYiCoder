//! Tests for the approval card renderer, split from approval.rs so the
//! production file stays under the file-size gate.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::run::{ApprovalScope, DelegationSource};
use ratatui::buffer::Buffer;
use ratatui::style::Color;

use std::time::{Duration, Instant};

use super::args::{cap_first, diff_preview, entitlement_detail};
use super::tool_question;
use crate::composition;
use crate::keys::handle_working;
use crate::pending_prompt::PendingPrompt;
use crate::records::Approval;
use crate::state::{App, Screen};
use crate::test_harness::{dump_buffer, render_buffer, render_text};
use crate::view::navigation::{KeyLabel, key_text};
use houyicoder_protocol::acp_wire::{
    APPROVAL_NO_LABEL, APPROVAL_YES_LABEL, PermissionOption, PermissionOptionKind,
    format_remember_label,
};
use houyicoder_protocol::envelope::RequestId;
use houyicoder_protocol::extension::ENTITLEMENT_TOOL;
use houyicoder_protocol::frontend::permission::{AskSource, RiskTier};
use serde_json::json;

#[test]
fn test_diff_preview_edit_red() {
    let v = json!({"path": "a.rs", "old_string": "foo()", "new_string": "bar()"});
    let lines = diff_preview("edit", &v).expect("preview");
    // one old line (-foo()) + one new line (+bar()) = 2.
    assert_eq!(lines.len(), 2);
}

#[test]
fn test_diff_preview_multiedit_multi() {
    let v = json!({"path": "a.rs", "edits": [
        {"old_string": "a", "new_string": "b"},
        {"old_string": "c", "new_string": "d"}
    ]});
    let lines = diff_preview("multiedit", &v).expect("preview");
    // 2 "edit N:" headers + 2 old + 2 new = 6.
    assert_eq!(lines.len(), 6);
}

#[test]
fn test_diff_preview_other_tool() {
    assert!(diff_preview("bash", &json!({"command": "ls"})).is_none());
}

#[test]
fn test_diff_preview_malformed_none() {
    assert!(diff_preview("edit", &json!({"path": "a.rs"})).is_none());
}

/// The card a write is approved on shows every kept line of the pair it asks
/// about. A count would ask the user to consent to lines the card did not
/// print, including any line the write leaves unchanged in the middle of the
/// region it replaces.
#[test]
fn test_diff_preview_keeps_lines() {
    let old = (0..12)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let new = format!("{old}\nline 12");
    let lines = diff_preview(
        "edit",
        &json!({"path": "a.rs", "old_string": old, "new_string": new}),
    )
    .expect("preview");
    let shown: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
    assert!(
        shown.iter().any(|line| line.contains(" line 5")),
        "a kept line in the middle of the pair is on the card: {shown:?}"
    );
    assert!(
        !shown.iter().any(|line| line.contains("unchanged")),
        "no kept line stands behind a count: {shown:?}"
    );
}

#[test]
fn test_cap_first_uppercases() {
    assert_eq!(cap_first("bash"), "Bash");
    assert_eq!(cap_first("edit"), "Edit");
}

#[test]
fn test_cap_first_empty() {
    assert_eq!(cap_first(""), "");
}

#[test]
fn test_render_no_heavy_border() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"find . -type f | wc -l"}"#.into(),
            reason: "agent wants to run this tool".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    // The heavy double-border box chars must not appear.
    for ch in ['╔', '╗', '╚', '╝', '║', '═'] {
        assert!(
            !out.contains(ch),
            "heavy border char '{ch}' should be gone, got:\n{out}"
        );
    }
}

#[test]
fn test_render_separator_and_question() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"find . -type f | wc -l"}"#.into(),
            reason: "agent wants to run this tool".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    // Thin separator line present, drawn in the active glyph grade.
    let rule = detect_glyph_set().rule_char();
    assert!(
        out.contains(&rule.to_string().repeat(10)),
        "separator line missing:\n{out}"
    );
    // The tool's own question is present.
    assert!(
        out.contains("Run this command?"),
        "question missing:\n{out}"
    );
    // Numbered Yes/Yes-don't-ask/No options present (aligned order).
    assert!(out.contains("1. Yes"), "Yes option missing:\n{out}");
    assert!(
        out.contains("2. Yes, and don't ask again"),
        "dont-ask option missing:\n{out}"
    );
    assert!(out.contains("3. No"), "No option missing:\n{out}");
    // Cursor marker on the focused (Yes) option.
    assert!(
        out.contains(detect_glyph_set().picker_cursor().trim_end()),
        "cursor marker missing:\n{out}"
    );
    // Bottom hint present.
    assert!(out.contains("Esc cancel"), "hint line missing:\n{out}");
    // The actual command text is shown (not just raw JSON).
    assert!(
        out.contains("find . -type f | wc -l"),
        "command text missing:\n{out}"
    );
}

#[test]
fn test_render_cursor_on_reject() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"ls"}"#.into(),
            reason: "test".into(),
            selected: 1,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    let lines: Vec<&str> = out.lines().collect();
    // Find the Yes line and the No line. The cursor marker should be
    // on the No line (selected=1), not on the Yes line.
    let yes_line = lines
        .iter()
        .find(|l| l.contains("1. Yes"))
        .expect("Yes line");
    let no_line = lines.iter().find(|l| l.contains("3. No")).expect("No line");
    let cursor = detect_glyph_set().picker_cursor().trim_end();
    assert!(
        !yes_line.contains(cursor),
        "cursor should not be on Yes:\n{out}"
    );
    assert!(no_line.contains(cursor), "cursor should be on No:\n{out}");
}

#[test]
fn test_render_cursor_dont_ask() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"ls"}"#.into(),
            reason: "test".into(),
            selected: 2,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    let lines: Vec<&str> = out.lines().collect();
    let yes_line = lines
        .iter()
        .find(|l| l.contains("1. Yes"))
        .expect("Yes line");
    let dont_ask_line = lines
        .iter()
        .find(|l| l.contains("2. Yes, and don't ask again"))
        .expect("dont-ask line");
    let cursor = detect_glyph_set().picker_cursor().trim_end();
    assert!(
        !yes_line.contains(cursor),
        "cursor should not be on Yes:\n{out}"
    );
    assert!(
        dont_ask_line.contains(cursor),
        "cursor should be on dont-ask:\n{out}"
    );
}

/// The reason the gate produced renders as the card's reason line, so the
/// user reads why they are being asked instead of a generic prompt.
#[test]
fn test_renders_gate_reason_detail() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"rm -rf x"}"#.into(),
            reason: "rm needs confirmation".into(),
            source: Some(AskSource::Detection),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("rm needs confirmation"),
        "reason detail must render: {out}"
    );
    assert!(
        !out.contains("Detection:"),
        "the internal detection stage name must not print: {out}"
    );
    assert!(
        !out.contains("agent wants to run this tool"),
        "generic fallback must not show when a reason is present: {out}"
    );
}

/// A containment note renders on its own line beneath the reason.
#[test]
fn test_renders_containment_note_line() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"curl x"}"#.into(),
            reason: "network egress".into(),
            containment_note: Some("the sandbox will block this".into()),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("the sandbox will block this"),
        "containment note must render on its own line: {out}"
    );
}

/// A protected-path ask (source SystemSafety) hides the "Yes, and don't
/// ask again" option and renumbers No to 2: consent cannot override a
/// safety check, so the choice is not offered.
#[test]
fn test_system_safety_hides_option() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "edit".into(),
            args: r#"{"path":".git/config"}"#.into(),
            reason: "protected path".into(),
            source: Some(AskSource::SystemSafety),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        !out.contains("don't ask again"),
        "remember option must be hidden for a protected-path ask: {out}"
    );
    // No is renumbered to 2 (display), not 3.
    assert!(out.contains("2. No"), "No must be renumbered to 2: {out}");
    assert!(
        !out.contains("3. No"),
        "stale 3. No must not show when remember is hidden: {out}"
    );
    // Hint reflects the two-option layout: the footer names one key grammar
    // whatever the option count, so the numbered keys never appear.
    assert!(
        !out.contains("1/2/3 select"),
        "three-option hint must not show when remember is hidden: {out}"
    );
    let select = format!("{} select", key_text(KeyLabel::UpDown));
    assert!(out.contains(&select), "two-option hint missing: {out}");
    assert!(
        !out.contains("1/2 select"),
        "the numbered keys are not advertised: {out}"
    );
}

/// A two-option card (protected-path) should be vertically compact:
/// no blank line where the third option would be, and the hint line
/// immediately follows the No option. Count the non-empty lines
/// between the Yes option and the hint — they should be exactly one
/// (the No line), not two (No + blank).
#[test]
fn test_two_option_card_compact() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "edit".into(),
            args: r#"{"path":".git/config"}"#.into(),
            reason: "protected path".into(),
            source: Some(AskSource::SystemSafety),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    let lines: Vec<&str> = out.lines().collect();
    // Find the Yes line, then count non-empty lines until the hint.
    let yes_idx = lines
        .iter()
        .position(|l| l.contains("1. Yes"))
        .expect("Yes line");
    let hint_idx = lines
        .iter()
        .position(|l| l.contains("Esc cancel"))
        .expect("hint line");
    let between: usize = lines[yes_idx + 1..hint_idx]
        .iter()
        .filter(|l| !l.trim().is_empty())
        .count();
    assert_eq!(
        between, 1,
        "exactly one option (No) between Yes and hint, got {between}:\n{out}"
    );
}

/// A short protected-path Read ask uses its natural content height. The path,
/// reason, and question stay adjacent instead of splitting surplus card rows.
#[test]
fn test_read_card_compact() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "read".into(),
            args: r#"{"path":"/repo/.houyicoder/bash-output/out.log","max_bytes":5000}"#.into(),
            reason: "accessing a protected path needs confirmation".into(),
            source: Some(AskSource::SystemSafety),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    let lines: Vec<&str> = out.lines().collect();
    let positions = [
        lines
            .iter()
            .position(|line| line.contains("Read file"))
            .expect("header"),
        lines
            .iter()
            .position(|line| line.contains("/repo/.houyicoder/bash-output/out.log"))
            .expect("path"),
        lines
            .iter()
            .position(|line| line.contains("Protected path:"))
            .expect("reason"),
        lines
            .iter()
            .position(|line| line.contains("Read this file?"))
            .expect("question"),
        lines
            .iter()
            .position(|line| line.contains("1. Yes"))
            .expect("yes"),
        lines
            .iter()
            .position(|line| line.contains("2. No"))
            .expect("no"),
        lines
            .iter()
            .position(|line| line.contains("Esc cancel"))
            .expect("hint"),
    ];
    for pair in positions.windows(2) {
        assert_eq!(pair[1], pair[0] + 1, "card rows must be adjacent:\n{out}");
    }
    assert_eq!(
        app.ui.frame.layout.approval_rect.get().height,
        8,
        "separator plus seven content rows"
    );
    assert!(
        !out.contains("max_bytes"),
        "secondary JSON fields stay out of the path summary:\n{out}"
    );
}

/// A gate that could not read its stored rules escalates with the same safety
/// source a protected path uses, but the file, not a path policy, is what the
/// user must repair, so the card names the file.
#[test]
fn test_unreadable_rule_file_label() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "read".into(),
            args: r#"{"path":"/repo/src/lib.rs"}"#.into(),
            reason: "the user permission file /repo/user.json cannot be read".into(),
            source: Some(AskSource::SystemSafety),
            validator: Some("store_unreadable".into()),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Rule file unreadable:"),
        "the card names the unreadable rule file:\n{out}"
    );
    assert!(
        !out.contains("Protected path:"),
        "a rule file is not a path policy:\n{out}"
    );
}

/// A long command keeps both ends and wraps before the reason and options.
#[test]
fn test_long_command_wraps() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let long_cmd = format!(
        "python3 -c \"print('command-start'); payload='{}'; print('command-end')\"",
        "x".repeat(120)
    );
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&serde_json::json!({ "command": long_cmd })).unwrap(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("python3 -c"),
        "command head must remain: {out}"
    );
    assert!(
        out.contains("command-end"),
        "command tail must remain: {out}"
    );
    assert!(out.contains("Run this command?"), "question missing: {out}");
    assert!(out.contains("1. Yes"), "options missing: {out}");
    assert!(
        app.ui.frame.layout.approval_rect.get().height > 8,
        "wrapped command must increase card height"
    );

    let narrow = render_text(&app, 48, 36);
    assert!(
        narrow.contains("python3 -c"),
        "narrow head missing: {narrow}"
    );
    assert!(
        narrow.contains("command-end"),
        "narrow tail missing: {narrow}"
    );
    assert!(
        narrow.contains("1. Yes"),
        "narrow options missing: {narrow}"
    );
}

/// Explicit shell newlines remain visible instead of collapsing to a tail.
#[test]
fn test_multiline_command_visible() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::json!({
                "command": "python3 - <<'PY'\nprint('first-line')\nprint('last-line')\nPY"
            })
            .to_string(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));

    let out = render_text(&app, 60, 24);
    assert!(
        out.contains("python3 - <<'PY'"),
        "command head missing: {out}"
    );
    assert!(out.contains("first-line"), "command body missing: {out}");
    assert!(out.contains("last-line"), "command tail missing: {out}");
    assert!(out.contains("1. Yes"), "options missing: {out}");
}

/// A detection-sourced ask (not SystemSafety) keeps the remember option.
#[test]
fn test_non_safety_keeps_option() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"rm x"}"#.into(),
            reason: "rm needs confirmation".into(),
            source: Some(AskSource::Detection),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("don't ask again"),
        "remember option must show for a non-safety ask: {out}"
    );
    assert!(
        out.contains("3. No"),
        "No must stay 3 when remember shows: {out}"
    );
}

/// The entitlement card: its own title, the skill + blocked services
/// rendered as lines, the persistent authorize question, and the
/// two-option (Always allow / No) layout — no don't-ask-again.
#[test]
fn test_entitlement_card_two_option() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(RequestId(0), Approval {
        tool: ENTITLEMENT_TOOL.into(),
        args: r#"{"skill":"ego-browser","origin":"user","services":["com.citrolabs.ego.lite.ego-browser"]}"#
            .into(),
        reason: "deny-log discovery".into(),
        source: None,
        selected: 0,
        call_id: String::new(),
        options: Vec::new(),
        ..Default::default()
    }));
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("Sandbox entitlement"),
        "entitlement title missing: {out}"
    );
    assert!(
        out.contains("Skill ego-browser (user) was blocked from"),
        "skill + origin line missing: {out}"
    );
    assert!(
        out.contains("com.citrolabs.ego.lite.ego-browser"),
        "service line missing: {out}"
    );
    assert!(
        out.contains("Always authorize this service for ego-browser?"),
        "persistent authorize question missing: {out}"
    );
    assert!(
        out.contains("1. Always allow"),
        "persistent allow option missing: {out}"
    );
    assert!(
        !out.contains("don't ask again"),
        "remember option must be hidden for entitlement: {out}"
    );
    assert!(
        out.contains("2. No"),
        "No must be renumbered to 2 for entitlement: {out}"
    );
    assert!(
        out.contains(&format!("{} select", key_text(KeyLabel::UpDown))),
        "two-option hint missing for entitlement: {out}"
    );
    assert!(
        !out.contains("Entitlement command"),
        "generic tool-command title must not show for entitlement: {out}"
    );
}

/// The entitlement detail includes the triggering command, truncated
/// when the path is long (temp paths are very long).
#[test]
fn test_entitlement_detail_command_line() {
    let long_cmd = format!("/tmp/houyi-entitlement-repo-123456/{}", "x".repeat(80));
    let args = serde_json::json!({
        "skill": "ego-browser",
        "origin": "user",
        "services": ["com.citrolabs.ego.lite.ego-browser"],
        "command": long_cmd,
    })
    .to_string();
    let lines = entitlement_detail(serde_json::from_str(&args).ok().as_ref());
    let text: String = lines.iter().map(|l| l.to_string()).collect();
    assert!(
        text.contains("Command:"),
        "command line must be in detail: {text}"
    );
    assert!(
        text.contains('…'),
        "long command must be truncated with ellipsis: {text}"
    );
}

/// A multi-byte command at the 60-byte boundary must not panic.
/// Without floor_char_boundary, slicing at a byte offset that lands
/// inside a multi-byte character would panic.
#[test]
fn test_entitlement_detail_multibyte_safe() {
    // Emoji are 4 bytes each in UTF-8. 15 emoji = 60 bytes, so the
    // 60-byte boundary lands exactly at a char boundary. Add one
    // more byte's worth to force a mid-character split.
    let cmd = "\u{1F600}".repeat(15) + "x";
    let args = serde_json::json!({
        "skill": "ego-browser",
        "origin": "user",
        "services": ["x.y.z"],
        "command": cmd,
    })
    .to_string();
    // Must not panic — that is the entire assertion.
    let _lines = entitlement_detail(serde_json::from_str(&args).ok().as_ref());
}

mod cursor_priority;

/// Build the wire option set the server sends for a scoped network ask.
fn scoped_options(target: &str) -> Vec<PermissionOption> {
    vec![
        PermissionOption {
            option_id: "allow_once".into(),
            name: APPROVAL_YES_LABEL.into(),
            kind: PermissionOptionKind::AllowOnce,
            scope: None,
            meta: None,
        },
        PermissionOption {
            option_id: "allow_always".into(),
            name: format_remember_label(target, ApprovalScope::Session),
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
    ]
}

/// A network ask on a command that sets a variable first: the remember option
/// names the destination the server will install, not the command's first
/// word.
#[test]
fn test_card_names_destination() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let command = "CACERT=/opt/cacert.pem; curl -sS --cacert \"$CACERT\" \
                   \"https://api.github.com/repos/ray-project/ray/pulls/66986\" \
                   -o \"$TMPDIR/pr.json\"; python3 -c \"print(1)\"";
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: json!({ "command": command }).to_string(),
            reason: "this command reaches the network".into(),
            source: Some(AskSource::Detection),
            selected: 2,
            call_id: String::new(),
            options: scoped_options("curl https://api.github.com"),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 100, 24);
    assert!(
        out.contains("2. Yes, and don't ask again for curl https://api.github.com (this session)"),
        "remember option must name the destination:\n{out}"
    );
    assert!(
        !out.contains("for CACERT="),
        "remember option must not name the assignment:\n{out}"
    );
}

/// A remember option wide enough for a desktop card still fits a narrow one:
/// the row is clipped with an ellipsis instead of running past the frame edge.
#[test]
fn test_narrow_label_ellipsis() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let label = "/Users/von/workspace/repo/alpha, /Users/von/workspace/repo/beta";
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "write".into(),
            args: json!({ "path": "/tmp/x" }).to_string(),
            reason: "path outside the workspace".into(),
            source: Some(AskSource::Detection),
            selected: 2,
            call_id: String::new(),
            options: scoped_options(label),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 40, 24);
    let row = out
        .lines()
        .find(|line| line.contains("2. Yes"))
        .expect("remember option row");
    assert!(
        row.contains(detect_glyph_set().ellipsis()),
        "clipped row must say it continues: {row:?}"
    );
    assert!(row.chars().count() <= 40, "row must fit the card: {row:?}");
}

/// The remember row keeps the lifetime it states when the card is narrow: the
/// effect is shortened, the tail the user chooses by is not. The tail is what
/// tells a session preference from a workspace one.
#[test]
fn test_narrow_row_keeps_lifetime() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let label = "/Users/von/workspace/repo/alpha, /Users/von/workspace/repo/beta (this session)";
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "write".into(),
            args: json!({ "path": "/tmp/x" }).to_string(),
            reason: "path outside the workspace".into(),
            source: Some(AskSource::Detection),
            selected: 2,
            call_id: String::new(),
            options: scoped_options(label),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 40, 24);
    let row = out
        .lines()
        .find(|line| line.contains("2. Yes"))
        .expect("remember option row");
    assert!(
        row.ends_with("(this session)"),
        "the lifetime must survive clipping: {row:?}"
    );
    assert!(row.chars().count() <= 40, "row must fit the card: {row:?}");
}

/// A command whose destination cannot be named: the server sends no remember
/// option, so the card renders two choices instead of promising one it cannot
/// install.
#[test]
fn test_no_destination_hides_remember() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: json!({ "command": "curl \"$DYNAMIC_URL\"" }).to_string(),
            reason: "this command reaches the network".into(),
            source: Some(AskSource::Detection),
            selected: 0,
            call_id: String::new(),
            options: vec![
                PermissionOption {
                    option_id: "allow_once".into(),
                    name: APPROVAL_YES_LABEL.into(),
                    kind: PermissionOptionKind::AllowOnce,
                    scope: None,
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
        },
    ));
    let out = render_text(&app, 100, 24);
    assert!(out.contains("1. Yes"), "yes option missing:\n{out}");
    assert!(out.contains("2. No"), "no option missing:\n{out}");
    assert!(
        !out.contains("don't ask again"),
        "no remember option may appear:\n{out}"
    );
    assert!(
        !out.contains("3. No"),
        "a two-option card numbers No as 2:\n{out}"
    );
}

/// A child's ask is labelled as one. Several delegations can be in flight, so
/// a card that reads like the parent's own ask makes the user answer for the
/// wrong agent.
#[test]
fn test_render_labels_subagent_ask() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"cargo test"}"#.into(),
            reason: "this command reaches the network".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            delegation: Some(DelegationSource {
                child_id: "child-1".into(),
                subagent_type: "verify".into(),
            }),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 90, 24);
    assert!(
        out.contains("verify (subagent)"),
        "the card must name the child that is asking:\n{out}"
    );
    assert!(
        out.contains(detect_glyph_set().delegation_marker()),
        "the marker distinguishes a child ask at a glance:\n{out}"
    );
}

/// A parent's own ask carries no subagent marker.
#[test]
fn test_render_parent_ask_plain() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"cargo test"}"#.into(),
            reason: "this command reaches the network".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 90, 24);
    assert!(
        !out.contains("(subagent)"),
        "no marker for a parent ask:\n{out}"
    );
}

/// A command with more lines than the card can hold still leaves the question
/// and the options on screen, which is what the user has to act on.
#[test]
fn test_long_command_keeps_question() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let command: Vec<String> = (1..=40).map(|i| format!("echo step-{i}")).collect();
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&serde_json::json!({ "command": command.join("\n") }))
                .unwrap(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    for (width, height) in [(100u16, 40u16), (60, 16)] {
        let out = render_text(&app, width, height);
        assert!(out.contains("echo step-1"), "{height}: {out}");
        assert!(out.contains("echo step-40"), "{height}: {out}");
        assert!(out.contains("more lines"), "{height}: {out}");
        assert!(!out.contains("echo step-20"), "{height}: {out}");
        assert!(out.contains("Run this command?"), "{height}: {out}");
        assert!(out.contains("1. Yes"), "{height}: {out}");
        assert!(!out.contains("Ctrl+O"), "{height}: {out}");
    }
}

/// The expand key shows the rows the collapsed block released, so a user who
/// has to read the middle of a long command is not left with a summary.
#[test]
fn test_expanded_card_shows_middle() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    let command: Vec<String> = (1..=20).map(|i| format!("echo step-{i}")).collect();
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&serde_json::json!({ "command": command.join("\n") }))
                .unwrap(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let collapsed = render_text(&app, 100, 40);
    assert!(!collapsed.contains("echo step-10"), "{collapsed}");
    assert!(collapsed.contains("more lines"), "{collapsed}");

    let toggle = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    handle_working(&mut app, toggle);
    let expanded = render_text(&app, 100, 40);
    assert!(expanded.contains("echo step-10"), "{expanded}");
    assert!(!expanded.contains("more lines"), "{expanded}");
    assert!(expanded.contains("show less"), "{expanded}");
    assert!(expanded.contains("Run this command?"), "{expanded}");

    handle_working(&mut app, toggle);
    let again = render_text(&app, 100, 40);
    assert!(!again.contains("echo step-10"), "{again}");
    assert!(again.contains("more lines"), "{again}");
}

/// A short terminal with a multi-line input under the card gives the argument
/// block nothing rather than pushing the input box or the question off the
/// screen.
#[test]
fn test_card_fits_short_terminal() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui
        .input
        .editor
        .set("first line\nsecond line\nthird line\n".into());
    let command: Vec<String> = (1..=40).map(|i| format!("echo item-{i}")).collect();
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&serde_json::json!({ "command": command.join("\n") }))
                .unwrap(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    for height in [14u16, 12] {
        let out = render_text(&app, 60, height);
        assert!(out.contains("Run this command?"), "{height}: {out}");
        assert!(out.contains("1. Yes"), "{height}: {out}");
        assert!(
            out.contains("2. Yes, and don't ask again"),
            "every option stays selectable on screen: {height}: {out}"
        );
        assert!(out.contains("3. No"), "{height}: {out}");
        assert!(
            out.contains("third line"),
            "the input the user is typing into stays visible: {height}: {out}"
        );
        assert!(
            !out.contains("echo item-1"),
            "no room for argument rows: {height}: {out}"
        );
    }
}

/// When the card cannot hold everything, the context gives way before the
/// choice: the reason and the argument rows go, the question and every option
/// stay, and the input box the user is typing into keeps its rows.
#[test]
fn test_short_card_options() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui
        .input
        .editor
        .set("first line\nsecond line\nthird line\n".into());
    let command: Vec<String> = (1..=40).map(|i| format!("echo item-{i}")).collect();
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&serde_json::json!({ "command": command.join("\n") }))
                .unwrap(),
            reason: "this command writes outside the workspace and reaches the network".into(),
            source: Some(AskSource::Detection),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 60, 12);
    assert!(out.contains("Run this command?"), "{out}");
    assert!(out.contains("1. Yes"), "{out}");
    assert!(out.contains("2. Yes, and don't ask again"), "{out}");
    assert!(out.contains("3. No"), "{out}");
    assert!(
        out.contains("third line"),
        "the caret keeps its rows: {out}"
    );
    assert!(
        !out.contains("this command writes outside"),
        "the reason is what the card releases first: {out}"
    );
}

/// A card with room for itself but not for the transcript still draws the
/// question and every option: the approval is what the keys answer, and the
/// transcript regrows once it is answered.
#[test]
fn test_tight_slot_keeps_options() {
    let app = app_with_draft_card(0);
    let out = render_text(&app, 60, 9);
    assert!(out.contains("Run this command?"), "{out}");
    assert!(out.contains("1. Yes"), "{out}");
    assert!(out.contains("2. Yes, and don't ask again"), "{out}");
    assert!(out.contains("3. No"), "{out}");
}

/// Below the rows the question and the list need, the card falls back to the
/// option the keys will act on. A narrowed terminal must never hide the
/// verdict that Enter confirms.
#[test]
fn test_narrow_card_shows_focus() {
    let out = render_text(&app_with_draft_card(0), 60, 7);
    assert!(out.contains("1. Yes"), "the focused option stays: {out}");
    assert!(
        out.contains("Enter confirm"),
        "and says what Enter does: {out}"
    );
    assert!(
        !out.contains("3. No"),
        "the rows the slot cannot hold are dropped whole: {out}"
    );
    let out = render_text(&app_with_draft_card(1), 60, 7);
    assert!(out.contains("3. No"), "focus follows the selection: {out}");
    assert!(!out.contains("1. Yes"), "{out}");
}

/// A working surface holding a draft long enough to crowd the card, and a
/// card focused on the given option.
/// A two-option card that can still auto-approve: the server sent an option
/// set with no remember entry, so the card has two options while staying a
/// ramp-eligible ask. This is the shape whose Yes label used to drop the
/// countdown. A protected-path card is also two-option, but it never
/// auto-approves, so it cannot carry this assertion.
fn card_app(selected: usize) -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"rm -rf /tmp/scratch"}"#.into(),
            reason: "this command removes a directory".into(),
            selected,
            tier: Some(RiskTier::Countdown),
            call_id: String::new(),
            options: vec![
                PermissionOption {
                    option_id: "allow_once".into(),
                    name: "Yes".into(),
                    kind: PermissionOptionKind::AllowOnce,
                    scope: None,
                    meta: None,
                },
                PermissionOption {
                    option_id: "reject_once".into(),
                    name: "No".into(),
                    kind: PermissionOptionKind::RejectOnce,
                    scope: None,
                    meta: None,
                },
            ],
            ..Default::default()
        },
    ));
    app
}

fn app_with_draft_card(selected: usize) -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui
        .input
        .editor
        .set("first line\nsecond line\nthird line\nfourth line\n".into());
    let command: Vec<String> = (1..=40).map(|i| format!("echo item-{i}")).collect();
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&serde_json::json!({ "command": command.join("\n") }))
                .unwrap(),
            reason: "this command writes outside the workspace".into(),
            source: Some(AskSource::Detection),
            selected,
            tier: Some(RiskTier::Countdown),
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    app
}

/// A reason that arrived without a source renders the sentence alone rather
/// than opening on a bare colon.
#[test]
fn test_reason_without_label_plain() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"cargo test"}"#.into(),
            reason: "agent wants to run this tool".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 90, 24);
    assert!(
        out.contains("agent wants to run this tool"),
        "the reason must stay:\n{out}"
    );
    assert!(
        !out.contains(": agent wants to run this tool"),
        "no leading colon without a label:\n{out}"
    );
}

/// A two-option card shows the countdown on its Yes option, the same way the
/// three-option card does. Both cards can carry a running timer, and a bare
/// Yes on this one hid the one thing that told the user the decision was
/// about to be made for them.
#[test]
fn test_two_option_countdown() {
    let mut app = card_app(0);
    {
        let card = app.approval_mut().expect("card");
        card.start_auto_approve(7);
    }
    let out = render_text(&app, 100, 30);
    assert!(
        out.contains("Yes (auto in"),
        "the Yes option names the countdown: {out}"
    );
    assert!(
        out.contains("Auto-approves in"),
        "and the card says what is about to happen: {out}"
    );
    assert!(
        out.contains("any key to pause"),
        "and how to stop it: {out}"
    );
}

/// The countdown redraws once per second. The shell repaints only on the dirty
/// flag, so a tick that answers false for every second but the last leaves the
/// figure frozen at its opening value until it fires.
#[test]
fn test_countdown_repaints() {
    let mut app = card_app(0);
    {
        let card = app.approval_mut().expect("card");
        card.start_auto_approve(7);
    }
    let now = Instant::now();
    assert!(
        app.tick_auto_approve(now),
        "the first tick records the opening figure"
    );
    assert!(
        !app.tick_auto_approve(now),
        "the same second does not repaint again"
    );
    assert!(
        app.tick_auto_approve(now + Duration::from_secs(1)),
        "the next second is a visible change"
    );
}

/// A card with no countdown never reports a change: the tick exists for the
/// figure, and a card that shows none has nothing to repaint.
#[test]
fn test_tick_without_countdown() {
    let mut app = card_app(0);
    assert!(!app.tick_auto_approve(Instant::now()));
}

/// ATTACK by counterexample: a countdown that is cancelled and then re-armed.
/// start_auto_approve leaves shown_secs carrying the figure from the cancelled
/// run, so the re-armed countdown opens on a stale number and the first second
/// of movement is never painted.
#[test]
fn test_rearm_repaints() {
    let mut app = card_app(0);
    {
        let card = app.approval_mut().expect("card");
        card.start_auto_approve(7);
    }
    let t0 = Instant::now();
    assert!(app.tick_auto_approve(t0), "first figure recorded");

    // The user presses a navigation key, which cancels the countdown.
    {
        let card = app.approval_mut().expect("card");
        card.cancel_auto_approve();
    }

    // A later keystroke puts the cursor back on Yes and the card re-arms.
    {
        let card = app.approval_mut().expect("card");
        card.start_auto_approve(30);
    }
    // The re-armed countdown opens at 30s. Nothing has painted that figure
    // yet, so the next tick must report a change.
    assert!(
        app.tick_auto_approve(Instant::now()),
        "a re-armed countdown paints its opening figure"
    );
}

/// ATTACK by counterexample, the same delay twice. The user cancels on Yes,
/// moves away, comes back: the card re-arms with the same seven seconds. The
/// recorded figure still says seven, so the opening tick of the new countdown
/// reports no change and the card draws the old deadline's number.
#[test]
fn test_rearm_same_delay_paints() {
    let mut app = card_app(0);
    {
        let card = app.approval_mut().expect("card");
        card.start_auto_approve(7);
    }
    assert!(app.tick_auto_approve(Instant::now()));

    {
        let card = app.approval_mut().expect("card");
        card.cancel_auto_approve();
        card.start_auto_approve(7);
    }
    assert!(
        app.tick_auto_approve(Instant::now()),
        "a countdown re-armed with the same delay still paints its opening figure"
    );
}

/// A card that can never auto-approve marks the question as needing a human
/// verdict. The absence of a countdown is the decision being the user's, and a
/// bare Yes reads as a timer that has not started — which is exactly how the
/// countdown gets reported as broken.
#[test]
fn test_manual_card_names_review() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"nc example.com 80"}"#.into(),
            reason: "this command opens a network connection".into(),
            validator: Some("network_egress".into()),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&app, 100, 30);
    let question = out
        .lines()
        .find(|l| l.contains("Run this command?"))
        .unwrap_or_else(|| panic!("no question row:\n{out}"));
    assert!(
        question.contains("Requires your approval"),
        "the question says the decision is the user's: {question:?}"
    );
    let yes = out
        .lines()
        .find(|l| l.contains("1. Yes"))
        .unwrap_or_else(|| panic!("no Yes option:\n{out}"));
    assert!(
        !yes.contains("auto in") && !yes.contains("manual"),
        "the Yes option stays clean and promises no countdown: {yes:?}"
    );
}

/// A card that can auto-approve is unchanged: it shows the countdown and no
/// manual-review note, so the note marks the cards that need it rather than
/// every card.
#[test]
fn test_eligible_card_stays_plain() {
    let out = {
        let mut app = composition::app();
        app.ui.navigation.screen = Screen::Working;
        app.sessions.current.prompt = Some(PendingPrompt::approval_card(
            RequestId(0),
            Approval {
                tool: "bash".into(),
                args: r#"{"command":"ls"}"#.into(),
                reason: "runs a command".into(),
                selected: 0,
                tier: Some(RiskTier::Countdown),
                call_id: String::new(),
                options: Vec::new(),
                ..Default::default()
            },
        ));
        {
            let card = app.approval_mut().expect("card");
            card.start_auto_approve(7);
        }
        render_text(&app, 100, 30)
    };
    let yes = out
        .lines()
        .find(|l| l.contains("Yes"))
        .unwrap_or_else(|| panic!("no Yes option:\n{out}"));
    assert!(
        yes.contains("auto in"),
        "an eligible card keeps its countdown: {yes:?}"
    );
    assert!(
        !yes.contains("manual approval"),
        "and claims no manual review: {yes:?}"
    );
    assert!(
        !out.contains("Requires your approval"),
        "an eligible card carries no manual-review badge: {out}"
    );
}

/// Expanding a long command on a short terminal never moves the input caret:
/// the card stays within its slot and keeps the question and every option
/// visible while the argument block takes only the room left over.
#[test]
fn test_expanded_card_keeps_caret() {
    for (width, height) in [(60u16, 12u16), (60, 24)] {
        let mut app = app_with_draft_card(0);
        let collapsed = render_buffer(&app, width, height);
        let collapsed_text = dump_buffer(&collapsed);
        let caret_row = collapsed_text
            .lines()
            .position(|line| line.contains("third line"))
            .unwrap_or_else(|| panic!("no draft row collapsed at {height}: {collapsed_text}"));
        app.approval_mut().expect("card").expanded = true;
        let expanded = render_buffer(&app, width, height);
        let expanded_text = dump_buffer(&expanded);
        let expanded_row = expanded_text
            .lines()
            .position(|line| line.contains("third line"))
            .unwrap_or_else(|| panic!("no draft row expanded at {height}: {expanded_text}"));
        assert_eq!(
            expanded_row, caret_row,
            "the caret row never moves when the card expands at {height}: {expanded_text}"
        );
        let expanded_rect = app.ui.frame.layout.approval_rect.get();
        assert!(
            expanded_rect.height <= height && expanded_rect.bottom() <= height,
            "the expanded card stays inside the screen: {expanded_rect:?}"
        );
        assert!(
            expanded_rect.bottom() <= expanded_row as u16,
            "the expanded card ends above the caret row: {expanded_rect:?} row {expanded_row}"
        );
        assert!(
            expanded_text.contains("Run this command?"),
            "{height}: {expanded_text}"
        );
        assert!(
            expanded_text.contains("1. Yes"),
            "{height}: {expanded_text}"
        );
        assert!(
            expanded_text.contains("2. Yes, and don't ask again"),
            "{height}: {expanded_text}"
        );
        assert!(expanded_text.contains("3. No"), "{height}: {expanded_text}");
        if height >= 24 {
            assert!(
                expanded_text.contains("show less") && !expanded_text.contains("more lines"),
                "the expanded block names its show-less toggle at {height}: {expanded_text}"
            );
        }
    }
}

/// The manual-review badge is yellow in the rendered cells, and an entitlement
/// ask, which can never auto-approve, carries the same badge on its question.
#[test]
fn test_manual_badge_style() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: r#"{"command":"rm -rf /tmp/scratch"}"#.into(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let buf = render_buffer(&app, 90, 24);
    assert_eq!(
        cell_fg_at_text(&buf, "Requires your approval"),
        Some(Color::Yellow),
        "the manual-review badge is yellow: {}",
        dump_buffer(&buf)
    );

    let mut entitled = composition::app();
    entitled.ui.navigation.screen = Screen::Working;
    entitled.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: ENTITLEMENT_TOOL.into(),
            args: serde_json::to_string(&json!({
                "skill": "probe",
                "services": ["com.apple.x"],
            }))
            .unwrap(),
            reason: "needs a service".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let buf = render_buffer(&entitled, 90, 24);
    let text = dump_buffer(&buf);
    assert!(
        text.contains("Always authorize this service for probe?"),
        "{text}"
    );
    assert_eq!(
        cell_fg_at_text(&buf, "Requires your approval"),
        Some(Color::Yellow),
        "the entitlement card carries the same badge: {text}"
    );
}

/// Each tool names its own question so the card says what the user is
/// approving; everything else asks the command question.
#[test]
fn test_tool_question_per_tool() {
    assert_eq!(tool_question("read"), "Read this file?");
    assert_eq!(tool_question("write"), "Write this file?");
    assert_eq!(tool_question("edit"), "Edit this file?");
    assert_eq!(tool_question("multiedit"), "Edit this file?");
    assert_eq!(tool_question("bash"), "Run this command?");
    assert_eq!(tool_question("unknown"), "Run this command?");
}

/// A server that sent no options still gets a fallback remember label shaped
/// like the server's own wording for a skill and a plain command.
#[test]
fn test_fallback_remember_label() {
    let mut skill = composition::app();
    skill.ui.navigation.screen = Screen::Working;
    skill.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "skill".into(),
            args: serde_json::to_string(&json!({ "skill": "probe" })).unwrap(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&skill, 90, 24);
    assert!(
        out.contains("Yes, and don't ask again for skill probe (this workspace)"),
        "{out}"
    );

    let mut shell = composition::app();
    shell.ui.navigation.screen = Screen::Working;
    shell.sessions.current.prompt = Some(PendingPrompt::approval_card(
        RequestId(0),
        Approval {
            tool: "bash".into(),
            args: serde_json::to_string(&json!({
                "command": "CACERT=/opt/ca.pem curl https://example.test"
            }))
            .unwrap(),
            reason: "test".into(),
            selected: 0,
            call_id: String::new(),
            options: Vec::new(),
            ..Default::default()
        },
    ));
    let out = render_text(&shell, 90, 24);
    assert!(
        out.contains("Yes, and don't ask again for curl commands (this workspace)"),
        "{out}"
    );
}

fn cell_fg_at_text(buf: &Buffer, needle: &str) -> Option<Color> {
    let area = buf.area();
    for y in 0..area.height {
        let mut row = String::new();
        for x in 0..area.width {
            row.push_str(buf.cell((x, y)).expect("cell").symbol());
        }
        if let Some(byte) = row.find(needle) {
            let column = row[..byte].chars().count() as u16;
            return buf.cell((column, y)).and_then(|cell| cell.style().fg);
        }
    }
    None
}
