//! Tests for the fence entrypoint's argument protocol and status words.

use super::*;

fn args(list: &[&str]) -> std::vec::IntoIter<String> {
    list.iter()
        .map(|item| (*item).to_string())
        .collect::<Vec<_>>()
        .into_iter()
}

/// Probe mode takes grants with no command.
#[test]
fn test_probe_with_grants() {
    let parsed = parse_args(args(&["--probe", "--write", "/tmp/ws", "--read", "/opt"]))
        .expect("probe parses");
    assert!(parsed.probe);
    assert_eq!(parsed.writes, vec!["/tmp/ws"]);
    assert_eq!(parsed.reads, vec!["/opt"]);
    assert_eq!(parsed.command, None);
}

/// The command follows the separator, and stops the parse.
#[test]
fn test_command_after_separator() {
    let parsed = parse_args(args(&["--write", "/w", "--", "echo hi"])).expect("run parses");
    assert!(!parsed.probe);
    assert_eq!(parsed.command.as_deref(), Some("echo hi"));
}

/// A grant flag without its directory is refused rather than silently
/// dropping the grant.
#[test]
fn test_rejects_missing_value() {
    assert!(parse_args(args(&["--read"])).is_err());
    assert!(parse_args(args(&["--write"])).is_err());
}

/// A run needs a command; a probe does not.
#[test]
fn test_requires_command() {
    assert!(parse_args(args(&[])).is_err());
    assert!(parse_args(args(&["--write", "/w"])).is_err());
    assert!(parse_args(args(&["--probe"])).is_ok());
}

#[test]
fn test_rejects_unknown_argument() {
    assert!(parse_args(args(&["--fence", "/w"])).is_err());
}

/// Every outcome maps to one protocol word, and a failure keeps its reason.
#[test]
fn test_probe_words() {
    assert_eq!(probe_word(&fence::Outcome::Enforced), "enforced");
    assert_eq!(
        probe_word(&fence::Outcome::EnforcedPartial),
        "enforced-partial"
    );
    assert_eq!(probe_word(&fence::Outcome::NotEnforced), "not-enforced");
    assert_eq!(probe_word(&fence::Outcome::Unavailable), "unavailable");
    assert_eq!(
        probe_word(&fence::Outcome::Failed("no landlock".into())),
        "failed:no landlock"
    );
}

/// Every outcome except a failed ruleset allows the command to run; a
/// failed ruleset refuses it.
#[test]
fn test_report_outcome_allows_execution() {
    assert!(report_outcome(&fence::Outcome::Enforced));
    assert!(report_outcome(&fence::Outcome::EnforcedPartial));
    assert!(report_outcome(&fence::Outcome::NotEnforced));
    assert!(report_outcome(&fence::Outcome::Unavailable));
    assert!(!report_outcome(&fence::Outcome::Failed(
        "no ruleset".into()
    )));
}

/// The plan for a probe prints the status word; the plan for a run carries
/// whether the command may exec.
#[test]
fn test_plan_probe_and_run() {
    let probe = plan(FenceInvocation {
        probe: true,
        reads: vec![],
        writes: vec![],
        command: None,
    });
    assert!(matches!(probe, FenceAction::Probe(ref word) if !word.is_empty()));

    let run = plan(FenceInvocation {
        probe: false,
        reads: vec![],
        writes: vec![],
        command: Some("echo hi".into()),
    });
    match run {
        FenceAction::Exec { may_exec, command } => {
            assert_eq!(command, "echo hi");
            let _ = may_exec;
        }
        _ => panic!("a run produces an Exec action"),
    }
}
