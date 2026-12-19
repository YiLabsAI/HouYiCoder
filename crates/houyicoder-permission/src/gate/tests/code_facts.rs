//! Typed interpreter effects as the gate reads them: a module attribute is
//! not a built-in name, string data decides nothing, and a prefix rule cannot
//! waive code the scan cannot read.

use super::*;
use crate::decision::{Decision, Outcome, RiskTier};
use crate::gate::DefaultModeGate;
use crate::mode::PermissionMode;
use crate::rule::{Effect, Rule, RuleContent};
use houyicoder_api::sandbox::{Containment, Coverage, SideEffect};
use std::path::PathBuf;
use std::sync::Arc;

fn auto_gate() -> DefaultModeGate {
    DefaultModeGate::with_mode(PermissionMode::Auto)
}

struct WriteFence;

impl Containment for WriteFence {
    fn coverage(&self) -> Coverage {
        Coverage::Fenced {
            writable_roots: vec![PathBuf::from("/ws")],
        }
    }
    fn would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
}

/// A script whose only heavy-looking words sit inside a regular expression
/// string is a read-only program and runs without a card.
#[test]
fn test_regex_script_allowed() {
    let gate = auto_gate();
    for command in [
        "python3 -c \"import re; p=re.compile('a'); print(p)\"",
        "python3 -c \"import re; r = re.compile('socket|kill|pgid|sudo'); print(r.pattern)\"",
    ] {
        assert_eq!(
            gate.decide(&bash_req(command)).outcome(),
            Outcome::Allow,
            "a regex reader must not ask: {command}"
        );
    }
}

/// A script that writes a file while carrying the same words in a pattern
/// string counts down under a write fence; the string is data, not network
/// or signal traffic.
#[test]
fn test_regex_write_counts_down() {
    let gate = auto_gate().with_containment(Arc::new(WriteFence));
    let command = "python3 -c \"import re; p=re.compile('socket|kill|pgid'); open('x', 'w').write(p.pattern)\"";
    match gate.decide(&bash_req(command)) {
        Decision::Ask(reason) => {
            assert_eq!(reason.tier, Some(RiskTier::Countdown), "{reason:?}");
            assert_eq!(reason.validator, "destructive_command", "{reason:?}");
            assert!(
                reason.detail.contains("writes or modifies files"),
                "the detail names the write: {}",
                reason.detail
            );
        }
        other => panic!("a writing script must ask: {other:?}"),
    }
}

/// A program path the shell forms from a variable cannot be verified, and
/// the card says which failure kept it.
#[test]
fn test_runtime_program_detail() {
    let gate = auto_gate().with_containment(Arc::new(WriteFence));
    match gate.decide(&bash_req("$TMPDIR/cc/gcc -c /dev/null")) {
        Decision::Ask(reason) => {
            assert_eq!(reason.tier, Some(RiskTier::Confirm), "{reason:?}");
            assert!(
                reason
                    .detail
                    .contains("executable path uses a runtime variable"),
                "the detail names the dynamic program: {}",
                reason.detail
            );
        }
        other => panic!("a runtime program must ask: {other:?}"),
    }
}

/// A local script that imports a workspace test module and dispatches by
/// name makes only dynamic local calls under a kernel write fence, so it
/// keeps the countdown tier instead of blocking at confirm.
#[test]
fn test_fenced_unknown_counts_down() {
    let gate = auto_gate().with_containment(Arc::new(WriteFence));
    let command = "python3 - <<'EOF'\nimport test_context_metrics as t\nfor n in dir(t):\n    getattr(t, n)()\nEOF";
    match gate.decide(&bash_req(command)) {
        Decision::Ask(reason) => {
            assert_eq!(reason.tier, Some(RiskTier::Countdown), "{reason:?}");
            assert_eq!(reason.validator, "destructive_command", "{reason:?}");
        }
        other => panic!("a dynamic local script must ask at countdown: {other:?}"),
    }
}

/// A script that names a real network client still holds at confirm while
/// the network axis is open, and the card names the network effect.
#[test]
fn test_fenced_network_confirms() {
    let gate = auto_gate().with_containment(Arc::new(WriteFence));
    let command = "python3 -c \"import socket; socket.socket()\"";
    match gate.decide(&bash_req(command)) {
        Decision::Ask(reason) => {
            assert_eq!(reason.tier, Some(RiskTier::Confirm), "{reason:?}");
            assert!(
                reason.detail.contains("network requests"),
                "the detail names the network: {}",
                reason.detail
            );
        }
        other => panic!("a network script must confirm: {other:?}"),
    }
}

/// A stored prefix rule naming an interpreter never waives inline code or a
/// heredoc body handed to it. The prefixes here name the inline form so the
/// code refusal, not the legacy-rule suppression, is what asks.
#[test]
fn test_prefix_rule_refuses_code() {
    let gate = auto_gate();
    gate.add_rule(
        Rule::with_content(
            "bash",
            RuleContent::Prefix("python3 -c".into()),
            Effect::Allow,
        )
        .unwrap(),
    )
    .expect("saved");
    gate.add_rule(
        Rule::with_content("bash", RuleContent::Prefix("bash -c".into()), Effect::Allow).unwrap(),
    )
    .expect("saved");
    gate.add_rule(
        Rule::with_content(
            "bash",
            RuleContent::Prefix("python3 -".into()),
            Effect::Allow,
        )
        .unwrap(),
    )
    .expect("saved");
    assert!(RuleContent::Prefix("python3 -".into()).matches_rule(
        "bash",
        "python3 - <<'EOF'\nimport os\nEOF",
        Effect::Allow
    ));
    for command in [
        "python3 -c 'import os; os.system(\"id\")'",
        "python3 - <<'EOF'\nimport os\nos.system(\"id\")\nEOF",
        "bash -c 'rm -rf build'",
    ] {
        assert_eq!(
            gate.decide(&bash_req(command)).outcome(),
            Outcome::Ask,
            "a prefix rule does not waive interpreter code: {command}"
        );
    }
}
