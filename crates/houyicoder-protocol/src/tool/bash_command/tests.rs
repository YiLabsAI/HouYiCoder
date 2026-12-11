//! Tests for this module.

use super::*;

#[test]
fn test_plain_command_word() {
    assert_eq!(simple_command_word("mv a b"), Some("mv"));
    assert_eq!(simple_command_word("  grep -n foo  "), Some("grep"));
}

#[test]
fn test_env_prefix_stripped() {
    assert_eq!(simple_command_word("FOO=bar mv a b"), Some("mv"));
    assert_eq!(simple_command_word("A=1 B=2 grep x"), Some("grep"));
}

/// A value holding an equals sign must not swallow the command word.
#[test]
fn test_env_value_with_equals() {
    assert_eq!(simple_command_word("URL=a=b curl x"), Some("curl"));
}

/// A token that only looks like an assignment (not a valid name) ends
/// the prefix scan, so it is treated as the command word itself.
#[test]
fn test_non_name_assignment_stops() {
    assert_eq!(simple_command_word("a-b=1 mv x y"), Some("a-b=1"));
}

#[test]
fn test_compound_rejected() {
    assert_eq!(simple_command_word("grep x | head"), None);
    assert_eq!(simple_command_word("mv a b && echo ok"), None);
    assert_eq!(simple_command_word("mv a b; ls"), None);
    assert_eq!(simple_command_word("mv a b || true"), None);
}

#[test]
fn test_empty_is_none() {
    assert_eq!(simple_command_word(""), None);
    assert_eq!(simple_command_word("   "), None);
}

/// A separator inside quotes stays within its stage, and a line break or an
/// unbalanced quote yields None.
#[test]
fn test_split_keeps_quoted_separator() {
    assert_eq!(
        split_top_level_stages("cd a && echo 'x;y' ; grep z"),
        Some(vec!["cd a ", " echo 'x;y' ", " grep z"])
    );
    assert_eq!(split_top_level_stages("a && b\nc"), None);
    assert_eq!(split_top_level_stages("echo 'open"), None);
}

/// A pipe is not a stage separator, and a quoted pipe is not a pipe.
#[test]
fn test_pipe_only_outside_quotes() {
    assert!(has_top_level_pipe("a | b"));
    assert!(!has_top_level_pipe("echo 'a|b'"));
    assert!(!has_top_level_pipe("a && b"));
}
