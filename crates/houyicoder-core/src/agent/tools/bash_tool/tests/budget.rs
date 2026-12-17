//! Foreground budget resolution for long but expected commands.

use super::super::budget::{gate_foreground_command, resolve_run_budgets};
use serde_json::json;
use std::time::Duration;

/// Commit and full gate commands extend the default foreground wait to
/// three minutes, including a leading cd or git -C directory switch.
#[test]
fn test_gate_commands_extend_budget() {
    for command in [
        "git commit -m \"fix: x\"",
        "git -C /repo commit -m x",
        "cd /repo && git commit -m x",
        "make check",
        "cd /repo && make check-full",
        "make verify",
        "LC_ALL=C make check",
    ] {
        assert!(gate_foreground_command(command), "{command}");
        let budgets = resolve_run_budgets(
            &json!({"command": command}),
            false,
            Some(Duration::from_secs(120)),
        );
        assert_eq!(
            budgets.background_after,
            Some(Duration::from_secs(180)),
            "{command}"
        );
    }
    for command in [
        "git status --short",
        "make quick-check",
        "cargo test",
        "echo make check",
    ] {
        assert!(!gate_foreground_command(command), "{command}");
        let budgets = resolve_run_budgets(
            &json!({"command": command}),
            false,
            Some(Duration::from_secs(120)),
        );
        assert_eq!(
            budgets.background_after,
            Some(Duration::from_secs(120)),
            "{command}"
        );
    }
}

/// A policy budget under five seconds stays as configured even for a gate
/// command, so background handover tests keep their millisecond window.
#[test]
fn test_short_budget_kept() {
    let budgets = resolve_run_budgets(
        &json!({"command": "make check"}),
        false,
        Some(Duration::from_millis(20)),
    );
    assert_eq!(budgets.background_after, Some(Duration::from_millis(20)));
}
