use super::*;
use crate::composition;
use crate::state::{Pane, Screen};
use crate::test_harness::render_text;
use houyicoder_protocol::frontend::hooks::HookEntry;

fn fw(name: &str) -> HookEntry {
    HookEntry {
        name: name.into(),
        events: vec![name.into()],
        source: "framework".into(),
        fired: false,
        summary: "event def".into(),
        description: String::new(),
    }
}

fn hook(event: &str, source: &str) -> HookEntry {
    HookEntry {
        name: format!("hook-for-{event}"),
        events: vec![event.into()],
        source: source.into(),
        fired: false,
        summary: String::new(),
        description: String::new(),
    }
}

#[test]
fn test_count_zero_no_hooks() {
    let entries = vec![fw("PreToolUse"), fw("PostToolUse")];
    assert_eq!(configured_count(&entries, "PreToolUse"), 0);
}

#[test]
fn test_count_one_match() {
    let entries = vec![fw("PreToolUse"), hook("PreToolUse", "user")];
    assert_eq!(configured_count(&entries, "PreToolUse"), 1);
}

#[test]
fn test_count_skips_framework() {
    let entries = vec![fw("PreToolUse"), hook("PreToolUse", "framework")];
    assert_eq!(configured_count(&entries, "PreToolUse"), 0);
}

#[test]
fn test_total_non_framework() {
    let entries = vec![
        fw("PreToolUse"),
        hook("PreToolUse", "user"),
        hook("PostToolUse", "plugin"),
        fw("PostToolUse"),
    ];
    assert_eq!(total_configured(&entries), 2);
}

#[test]
fn test_empty_hooks_subtitle_merges() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Hooks;
    app.sessions.current.capabilities.hooks.entries = vec![fw("PreToolUse")];
    let out = render_text(&app, 80, 24);
    assert!(
        out.contains("No custom hooks configured (edit settings.json to add)"),
        "empty subtitle merges the hint: {out}"
    );
    assert!(!out.contains("0 hooks configured"), "{out}");
    assert!(!out.contains("read-only;"), "no extra hint row: {out}");
}

#[test]
fn test_hooks_subtitle_shows_total() {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Hooks;
    app.sessions.current.capabilities.hooks.entries = vec![
        fw("PreToolUse"),
        hook("PreToolUse", "user"),
        hook("PostToolUse", "plugin"),
    ];
    let out = render_text(&app, 80, 24);
    assert!(out.contains("2 hooks configured"), "total: {out}");
    assert!(
        out.contains("read-only; edit settings.json to configure"),
        "hint row: {out}"
    );
}
