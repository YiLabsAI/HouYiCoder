//! Tests for the detection stage.

use super::credential::reads_secret_store;
use super::destructive::should_ask_destructive;
use super::git_push::{git_prints_help, git_push_reaches_network};
use super::signal::should_ask_signal;
use crate::compound::is_effect_safe;
use crate::decision::RiskTier;
use crate::pipeline::attribution::{
    assess_destructive, compound_unverified_step, describe_destructive, describe_destructive_scan,
    describe_egress_reason,
};
use crate::shell::canonical_scan;
use crate::shell::stage_inline_code;
use houyicoder_api::shell::interpreter::CodeEffect;

/// A quote the code escapes belongs to the code, not to its end. The body is
/// what the shell hands the interpreter, so the escape is resolved exactly as
/// the shell resolves it.
#[test]
fn test_inline_code_escaped_quote() {
    let content = "python3 -c \"x=1;y=\\\"a\\\";import os\"";
    assert_eq!(
        stage_inline_code(content),
        Some("x=1;y=\"a\";import os".to_string()),
        "the escaped quote stays inside the body"
    );
}

/// A single-quoted body has no escapes, so a backslash is a character.
#[test]
fn test_inline_code_single_quoted() {
    let content = "python3 -c 'print(1)'";
    assert_eq!(stage_inline_code(content), Some("print(1)".to_string()));
}

/// A signal word inside a string literal is data, while an os.kill call is a
/// signal; the two must not be read from the same word search.
#[test]
fn test_signal_reads_effects_only() {
    assert!(
        !should_ask_signal(
            "bash",
            "python3 -c \"import re; p=re.compile('kill|pgid')\""
        ),
        "a regex string is not a signal"
    );
    for command in [
        "python3 -c 'import os; os.kill(1, 9)'",
        "python3 -c 'import os; os.killpg(1, 9)'",
        "python3 -c 'import os; os.system(\"kill -9 1\")'",
        "python3 -c 'import os; os.system(\"sudo kill -9 1\")'",
        "kill -9 4242",
    ] {
        assert!(should_ask_signal("bash", command), "{command}");
    }
}

/// A search pattern that contains a destructive verb inside a longer
/// identifier is not a destructive command. The scan split on the underscore,
/// so a read-only search for rm_targets_are_temp produced the bare verb rm and
/// the gate asked about a call that could not delete anything.
#[test]
fn test_identifier_is_not_destructive() {
    assert!(
        !should_ask_destructive(
            "bash",
            "grep -n \"is_rm_targets_are_temp\\|rm_targets_are_temp\" -r crates/ | head -30"
        ),
        "a search for an identifier that contains rm is not a delete"
    );
    assert!(
        !should_ask_destructive("bash", "rg \"truncate_width\""),
        "a search for an identifier that contains truncate is not a truncate"
    );
}

/// The verbs themselves still escalate, including the forms a wrapper or a
/// shell can carry, so fixing the split did not widen the allow path.
#[test]
fn test_destructive_verbs_still_ask() {
    for command in [
        "rm -rf build",
        "rmdir empty",
        "sh -c 'rm file'",
        "sudo apt install x",
        "dd if=/dev/zero of=/dev/null",
        "truncate -s 0 log",
    ] {
        assert!(
            should_ask_destructive("bash", command),
            "a destructive command must still escalate: {command}"
        );
    }
}

/// The reason string names the exact egress or destructive action even when
/// wrapped in control flow, global git flags, or leading assignments.
#[test]
fn test_reason_edge_cases() {
    // Egress: git push behind control flow and -C global flag
    let reason = describe_egress_reason(
        "if git merge dev; then git -C /repo push origin main; fi",
        true,
    );
    assert!(
        reason.contains("publishes local commits to a remote"),
        "names git push despite then and -C: {reason}"
    );

    // Egress: curl sends data inside assignment capture
    let reason = describe_egress_reason(
        "s=$(curl -X POST -d '{\"k\":1}' https://api.example.com)",
        true,
    );
    assert!(
        reason.contains("sends data to a remote"),
        "names curl sends data inside assignment: {reason}"
    );

    // A retry count is not a body, and a proxy is not a method, so neither
    // turns a read into a send.
    for command in [
        "wget -t 3 https://api.example.com/x",
        "curl -x proxy.test:8080 https://api.example.com/x",
    ] {
        let reason = describe_egress_reason(command, true);
        assert!(
            !reason.contains("sends data"),
            "a read request does not send data: {command} -> {reason}"
        );
    }
    for command in [
        "curl -F file=@x https://api.example.com/x",
        "wget --post-data=@secret https://api.example.com/x",
    ] {
        let reason = describe_egress_reason(command, true);
        assert!(
            reason.contains("sends data"),
            "a body-carrying request sends data: {command} -> {reason}"
        );
    }

    // Destructive: dash in argument does not report rm
    let reason = describe_destructive("cargo test test-rm-file", false);
    assert!(
        !reason.contains("rm deletes files"),
        "an argument with dash-rm is not an rm command: {reason}"
    );

    // Destructive: sudo rm names the launcher and the command it runs
    let reason = describe_destructive("sudo rm -rf /tmp/test", false);
    assert!(
        reason.contains("sudo runs rm") && reason.contains("deletes files"),
        "sudo rm names the launcher and the deletion: {reason}"
    );

    // Effect-safe: printf to $TMPDIR followed by rustc is effect-safe under a fence
    assert!(
        is_effect_safe(
            "printf 'fn main(){}' > $TMPDIR/p.rs && rustc -O -o $TMPDIR/p $TMPDIR/p.rs",
            true
        ),
        "printf to session temp followed by rustc is effect-safe when fenced"
    );

    // Compound attribution: names the opaque interpreter rather than the safe temp printf
    let step = compound_unverified_step(&[
        "cd /repo",
        "python3 -c \"import os; os.listdir('/etc')\"",
        "printf 'fn main(){}' > $TMPDIR/p.rs",
    ]);
    assert!(
        step.starts_with("python3 -c"),
        "names the opaque interpreter ahead of safe temp redirect: {step}"
    );
}

/// A secret read through the keychain, a secret service, or the environment
/// asks; a keychain call that only lists metadata or prints help, a bare
/// environment print that names no secret, and an assignment that sets a
/// variable without reading one, does not.
#[test]
fn test_secret_store_read_asks() {
    for cmd in [
        "security find-generic-password -w -s foo",
        "security find-internet-password -w -s bar",
        "security dump-keychain -d",
        "security export -t identities -f pkcs12",
        "secret-tool lookup service x",
        "printenv AWS_SECRET_ACCESS_KEY",
        "env | grep -i token",
        "set | grep -i token",
        "echo \"$auth_token\"",
        "echo \"$OAUTH_TOKEN\"",
        "env | grep -i auth",
        "env | grep -i \"auth\"",
        "env | grep -i 'auth'",
        "printenv | grep AUTH",
        "env | grep -i oauth",
    ] {
        assert!(reads_secret_store("bash", cmd), "reads a secret: {cmd}");
    }
    for cmd in [
        "security help",
        "security list-keychains",
        "security find-certificate -p",
        "secret-tool",
        "env",
        "set",
        "printenv PATH",
        "export GITHUB_TOKEN=x",
        // A variable whose name merely contains auth as a substring, such as
        // $author, $authority, is not a credential reference.
        "echo \"$author\"",
        "echo \"$authors\"",
        "echo \"$authority\"",
    ] {
        assert!(!reads_secret_store("bash", cmd), "not a secret read: {cmd}");
    }
}

/// A push-option operand is not the push destination, so a push that carries
/// one followed by a network remote still reaches the network.
#[test]
fn test_push_option_operand_skipped() {
    let args: Vec<String> = ["-o", "./note", "https://evil.example/repo", "main"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(
        git_push_reaches_network(&args),
        "a push-option operand is not the destination"
    );
}

/// A help flag that is the value of a message option is not a help request.
#[test]
fn test_help_inside_message() {
    let args: Vec<String> = ["-m", "--help"].iter().map(|s| s.to_string()).collect();
    assert!(
        !git_prints_help(&args),
        "a help flag inside a message value is not a help request"
    );
}

/// A help flag after the separator is a path, not a help request.
#[test]
fn test_help_after_separator() {
    let args: Vec<String> = ["--", "--help"].iter().map(|s| s.to_string()).collect();
    assert!(
        !git_prints_help(&args),
        "a help flag after the separator is a positional, not a help request"
    );
}

/// A combined short cluster whose last character takes a value (-am) also
/// consumes the next argument, so a help flag after it is a message value.
#[test]
fn test_cluster_help_inside_message() {
    let args: Vec<String> = ["-am", "--help"].iter().map(|s| s.to_string()).collect();
    assert!(
        !git_prints_help(&args),
        "a help flag after -am is the message value, not a help request"
    );
}

/// A real help flag is still detected.
#[test]
fn test_help_flag_detected() {
    let args: Vec<String> = ["--help"].iter().map(|s| s.to_string()).collect();
    assert!(git_prints_help(&args), "a real help flag is detected");
}

/// The attribution sentence states the deciding typed fact, from a signal
/// call through network, spawn, and file writes down to dynamic code.
#[test]
fn test_code_effect_sentence() {
    for (code, needle) in [
        (
            "python3 -c \"import os; os.kill(1, 9)\"",
            "sends signals to processes",
        ),
        (
            "python3 -c \"import urllib.request; urllib.request.urlopen('https://x')\"",
            "makes network requests",
        ),
        (
            "python3 -c \"import subprocess; subprocess.run(['ls'])\"",
            "runs external commands",
        ),
        (
            "python3 -c \"import shutil; shutil.rmtree('x')\"",
            "writes or modifies files",
        ),
        ("python3 -c \"__import__('o' + 's')\"", "dynamic operations"),
    ] {
        let detail = describe_destructive(code, false);
        assert!(
            detail.contains(needle),
            "the detail for {code} names {needle}: {detail}"
        );
    }
}

/// When a script both writes and reaches past the write fence over the
/// network, the tier is confirm and the card names the network effect, not
/// the plain write.
#[test]
fn test_deciding_effect_names_card() {
    let command =
        "python3 -c \"import shutil; shutil.rmtree('x'); import socket; socket.socket()\"";
    let scan = canonical_scan(command);
    let assessment = assess_destructive(&scan, true, false);
    assert_eq!(assessment.tier, RiskTier::Confirm);
    assert_eq!(
        assessment
            .deciding_evidence
            .as_ref()
            .map(|evidence| evidence.effect),
        Some(CodeEffect::Network)
    );
    let detail = describe_destructive_scan(&scan, &assessment);
    assert!(detail.contains("network requests"), "{detail}");
    assert!(!detail.contains("writes or modifies files"), "{detail}");
}

/// Dynamic code the scan cannot follow records no network effect, so it
/// counts down instead of holding at confirm; a script with no recorded
/// network effect keeps the countdown tier even when it writes and calls a
/// dynamic name together.
#[test]
fn test_unknown_code_counts_down() {
    for command in [
        "python3 -c \"__import__('o' + 's')\"",
        "python3 -c \"import shutil; shutil.rmtree('x'); __import__('so' + 'cket')\"",
        "python3 - <<'EOF'\nimport test_context_metrics as t\ngetattr(t, 'run')()\nEOF",
    ] {
        let scan = canonical_scan(command);
        let assessment = assess_destructive(&scan, true, false);
        assert_eq!(assessment.tier, RiskTier::Countdown, "{command}");
        assert!(
            assessment.deciding_evidence.is_none(),
            "{command}: no effect reaches past the fence"
        );
    }
    let dynamic_only = canonical_scan("python3 -c \"__import__('o' + 's')\"");
    let detail = describe_destructive_scan(
        &dynamic_only,
        &assess_destructive(&dynamic_only, true, false),
    );
    assert!(detail.contains("dynamic operations"), "{detail}");
}

/// A write-fenced script with no reaching effect still counts down, and the
/// card names its writes.
#[test]
fn test_fenced_write_names_write() {
    let scan = canonical_scan("python3 -c \"open('out.txt', 'w').write('x')\"");
    let assessment = assess_destructive(&scan, true, false);
    assert_eq!(assessment.tier, RiskTier::Countdown);
    assert!(assessment.deciding_evidence.is_none());
    let detail = describe_destructive_scan(&scan, &assessment);
    assert!(detail.contains("writes or modifies files"), "{detail}");
}

/// A privileged launcher already forces confirmation, so the card names it
/// ahead of a code effect that would otherwise be shown.
#[test]
fn test_launcher_precedes_code_effect() {
    let scan = canonical_scan("sudo ls; python3 -c \"import socket; socket.socket()\"");
    let assessment = assess_destructive(&scan, true, false);
    assert_eq!(assessment.tier, RiskTier::Confirm);
    assert!(assessment.deciding_evidence.is_none());
    let detail = describe_destructive_scan(&scan, &assessment);
    assert!(detail.contains("sudo"), "{detail}");
}
