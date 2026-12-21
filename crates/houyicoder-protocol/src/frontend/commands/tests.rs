//! Tests for this module.

use super::*;

/// The COMMANDS table must list every variant exactly once, in ALL order,
/// so name()/help()/parse() never panic and ALL stays in sync.
#[test]
fn test_commands_table_covers() {
    assert_eq!(COMMANDS.len(), SlashCommand::ALL.len());
    let from_table: Vec<SlashCommand> = COMMANDS.iter().map(|d| d.variant).collect();
    assert_eq!(from_table, SlashCommand::ALL.to_vec());
    for v in SlashCommand::ALL {
        assert!(!v.name().is_empty());
        assert!(!v.help().is_empty());
    }
}

#[test]
fn test_parse_round_trips_names() {
    for v in SlashCommand::ALL {
        assert_eq!(SlashCommand::parse(v.name()), Some(v));
    }
}

#[test]
fn test_parse_rejects_unknown() {
    assert_eq!(SlashCommand::parse("/nope"), None);
    assert_eq!(SlashCommand::parse("login"), None);
}

/// Undo belongs to the sandbox pane, which lists the checkpoints and restores
/// the one the user picks. A top-level command for it would be a second way to
/// reach the same operation with no state to show first, so the name must stay
/// out of the palette and out of the parser.
#[test]
fn test_undo_command_removed() {
    assert_eq!(SlashCommand::parse("/undo"), None);
    assert!(
        SlashCommand::ALL.iter().all(|v| v.name() != "/undo"),
        "undo must not be registered as a top-level command"
    );
}

/// /debug is registered (parseable + has a name/help) so it is discoverable
/// in the palette like /status and /context, not a hidden string command.
#[test]
fn test_debug_is_registered() {
    assert_eq!(SlashCommand::parse("/debug"), Some(SlashCommand::Debug));
    assert!(SlashCommand::Debug.name().contains("debug"));
    assert!(!SlashCommand::Debug.help().is_empty());
}

/// /changelog replaces /release-notes without keeping an alias, so the old
/// placeholder name leaves the palette and parser.
#[test]
fn test_release_notes_removed() {
    assert_eq!(SlashCommand::parse("/release-notes"), None);
    assert!(
        SlashCommand::ALL
            .iter()
            .all(|v| v.name() != "/release-notes"),
        "release-notes must not be registered"
    );
    assert_eq!(
        SlashCommand::parse("/changelog"),
        Some(SlashCommand::Changelog)
    );
}

/// Every command help reads as a capitalized imperative phrase and carries no
/// hard-coded product name.
#[test]
fn test_command_help_capitalized() {
    for cmd in SlashCommand::ALL {
        let first = cmd.help().chars().next().expect("help is non-empty");
        assert!(
            first.is_uppercase(),
            "{} help starts lowercase: {}",
            cmd.name(),
            cmd.help()
        );
        let lower = cmd.help().to_lowercase();
        assert!(
            !lower.contains("hicoder") && !lower.contains("houyicoder"),
            "{} help carries a product name: {}",
            cmd.name(),
            cmd.help()
        );
    }
}

/// Arg-capable commands advertise a non-empty hint (so the palette can show it
/// after a space). Arg-incapable ones do not. Every takes_arg command must
/// have a hint, but a hint does not imply takes_arg (/resume /export /debug
/// take an optional arg but run argless on select).
#[test]
fn test_arg_hint_arg_capable() {
    for c in SlashCommand::ALL {
        if c.takes_arg() {
            assert!(
                !c.arg_hint().is_empty(),
                "{} takes an arg but has no hint",
                c.name()
            );
        }
    }
    // The optional-arg commands advertise a hint even though they are not
    // takes_arg (their argless form runs on select; the hint guides the
    // spaced form).
    for name in ["resume", "export", "debug"] {
        let cmd = SlashCommand::parse(&format!("/{name}"));
        let cmd = cmd.unwrap_or_else(|| panic!("{name} parsed"));
        assert!(
            !cmd.arg_hint().is_empty(),
            "{name} should advertise an arg hint"
        );
    }
}

#[test]
fn test_all_variants_runs_runtime() {
    // The const fn that builds ALL is evaluated at compile time for the
    // const; call it at runtime so its body is covered too.
    let v = all_variants();
    assert_eq!(v, SlashCommand::ALL);
    assert_eq!(v.len(), SlashCommand::ALL.len());
}
