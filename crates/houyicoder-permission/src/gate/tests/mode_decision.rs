use super::*;
use crate::consent::InMemoryConsentStore;
use crate::consent::args_key;
use crate::decision::{Decision, Outcome};
use crate::rule::{Effect, RuleContent};
use houyicoder_api::sandbox::{Containment, Coverage, SideEffect};
use houyicoder_api::shell::{PwshEdition, Shell};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread::sleep;
use std::time::Duration;

/// A fence that reports a covered session. The read-only waiver rests on the
/// fence's read visibility, so the tests asserting it attach one.
struct StubFence;

impl Containment for StubFence {
    fn coverage(&self) -> Coverage {
        Coverage::Fenced {
            writable_roots: vec![PathBuf::from("/ws")],
        }
    }
    fn would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
}

/// A Manual gate on a fenced session, the arrangement the waiver is written
/// for.
fn fenced_manual() -> DefaultModeGate {
    DefaultModeGate::with_mode(PermissionMode::Manual).with_containment(Arc::new(StubFence))
}

fn edit_req(path: &str) -> ToolRequest<'_> {
    let v: &'static Value = Box::leak(serde_json::json!({"path": path}).into());
    ToolRequest {
        tool_name: "edit",
        input: Some(v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    }
}

#[test]
fn test_manual_preserves_native() {
    // Manual asks before a tool that declares it needs approval; a read-only
    // tool still auto-allows.
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&req("read", false, true, false)).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_manual_readonly_allows() {
    // Manual waives its question for a shell command the read-only proof
    // accepts: a read subcommand of git, a bounded find, a search, a pipe of
    // reads, and a read that follows a literal move into a directory.
    let g = fenced_manual();
    for command in [
        "git status",
        "git log --oneline -5",
        "find . -type f | wc -l",
        "rg clippy crates/",
        "cd crates && head -20 lib.rs",
        "ls -la | sort | wc -l",
    ] {
        assert_eq!(
            g.decide(&bash_req(command)).outcome(),
            Outcome::Allow,
            "{command}"
        );
    }
}

/// A PowerShell session routes its read-only proof through the PowerShell
/// classifier: a read-only cmdlet is allowed, a dynamic one asks, and a
/// parenthesized subexpression never slips past.
#[test]
fn test_manual_powershell_session_readonly() {
    let g = fenced_manual();
    g.set_shell(Shell::PowerShell(PwshEdition::Core));
    for command in [
        "Get-ChildItem -Path src",
        "Get-Content -LiteralPath README.md",
        "Test-Path src",
    ] {
        assert_eq!(
            g.decide(&bash_req(command)).outcome(),
            Outcome::Allow,
            "a read-only cmdlet is allowed: {command}"
        );
    }
    for command in [
        "Get-Content (Remove-Item foo -PassThru)",
        "Get-ChildItem | Select-Object Name",
        "Remove-Item file",
    ] {
        assert_eq!(
            g.decide(&bash_req(command)).outcome(),
            Outcome::Ask,
            "a dynamic or write command asks: {command}"
        );
    }
}

/// The waiver depends on the fence's read visibility, so a session without a
/// fence keeps the mode's question for the same commands.
#[test]
fn test_manual_readonly_unfenced_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    for command in [
        "git status",
        "rg clippy crates/",
        "cd crates && head -20 lib.rs",
    ] {
        assert_eq!(
            g.decide(&bash_req(command)).outcome(),
            Outcome::Ask,
            "{command}"
        );
    }
}

/// A read-only command that names a credential path keeps Manual's question:
/// the proof covers what the command does, not what it would reveal.
#[test]
fn test_manual_secret_read_asks() {
    let g = fenced_manual();
    for command in [
        "cat ~/.ssh/id_rsa",
        "cat ~/.netrc",
        "head -n 1 ~/.aws/credentials",
    ] {
        assert_eq!(
            g.decide(&bash_req(command)).outcome(),
            Outcome::Ask,
            "{command}"
        );
    }
}

/// A search pattern is inert text, so masking it must never hide the file the
/// search reads. A credential path used as a search target keeps the question
/// under every spelling that supplies the pattern, while a marker spelled only
/// inside the pattern reads no file and must not raise a question.
#[test]
fn test_search_masks_only_pattern() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    for command in [
        "grep --regexp=root ~/.ssh/id_rsa",
        "grep -eroot ~/.ssh/id_rsa",
        "grep -rnefoo ~/.ssh/id_rsa",
        "rg --regexp=key ~/.ssh/id_rsa",
        "rg -ekey ~/.aws/credentials",
        "grep root ~/.ssh/id_rsa",
        "rg --pre=~/.claude/hooks/x.sh foo a.rs",
        "grep --exclude-from=~/.ssh/id_rsa foo a.rs",
    ] {
        assert_eq!(
            g.decide(&bash_req(command)).outcome(),
            Outcome::Ask,
            "reads a credential: {command}"
        );
    }
    for command in [
        "grep -A 3 '.ssh' crates/foo.rs",
        "grep -rnA 3 '.ssh' crates/foo.rs",
        "rg -g '*.rs' '.ssh' crates/foo.rs",
        "grep -rn '\\.ssh\\|' crates | head -20",
    ] {
        assert!(
            !matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "pattern only, reads no credential: {command}"
        );
    }
}

/// A command that changes something is not covered by the waiver, whether it
/// writes a file, records a commit, or redirects a reader's output.
#[test]
fn test_manual_write_asks() {
    let g = fenced_manual();
    for command in [
        "touch notes.md",
        "git commit -m x",
        "sort notes.txt -o out.txt",
    ] {
        assert_eq!(
            g.decide(&bash_req(command)).outcome(),
            Outcome::Ask,
            "{command}"
        );
    }
}

/// The waiver only shortens the mode's own question. A read that leaves the
/// workspace or reaches the network was already a question earlier in the
/// ladder, and stays one here.
#[test]
fn test_manual_egress_asks() {
    let g = fenced_manual();
    assert_eq!(
        g.decide(&bash_req("curl https://example.com")).outcome(),
        Outcome::Ask
    );
}

#[test]
fn test_auto_allows_safe_tools() {
    // Auto allows a destructive-flagged tool whose input carries no dangerous
    // content (the destructive gate keys on the command text, which is absent
    // here), so exec and filesystem both reach the Auto Allow default.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&req("edit", true, false, true)).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_auto_allows_plain_bash() {
    // Auto auto-approves a non-dangerous bash: a plain ls passed the
    // destructive (rm/sudo/redirect) and compound (&&/;/|) gates, so reaching
    // mode_default under Auto it is Allow.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("ls -la /tmp")).outcome(),
        Outcome::Allow
    ));
    assert_eq!(g.decide(&bash_req("echo hello")).outcome(), Outcome::Allow);
}

#[test]
fn test_auto_asks_destructive_rm() {
    // Auto still asks for rm — should_ask_destructive fires before
    // mode_default, so a destructive command asks regardless of mode.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/foo")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("sudo apt install x")).outcome(),
        Outcome::Ask
    ));
}

/// A fetch or a remote listing against the repository's own remotes only moves
/// local refs, so Auto runs it like any other read. A call that names a source
/// the user never configured still asks, and a push always asks.
#[test]
fn test_auto_fetch_configured_remote() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    for command in [
        "git fetch",
        "git fetch origin",
        "git fetch --all --prune",
        "git ls-remote origin HEAD",
    ] {
        assert!(
            !matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} reads configured remotes and must not ask"
        );
    }
    for command in [
        "git fetch https://example.invalid/repo",
        "git ls-remote git@example.invalid:repo",
        "git fetch --upload-pack=/tmp/x origin",
        "git push origin main",
        "git pull",
    ] {
        assert!(
            matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} reaches a destination the user did not configure, or sends work"
        );
    }
}

/// A remembered remote subcommand settles the network question for this
/// session, and a tool-level allow does not: one says the shell may run, the
/// other says it may reach the network.
#[test]
fn test_remembered_remote_op_settles() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    let req = bash_req("git push origin main");
    assert!(matches!(g.decide(&req).outcome(), Outcome::Ask));

    // A tool-level allow leaves the network question open.
    g.add_rule(Rule::new("bash", Effect::Allow).unwrap())
        .expect("saved");
    assert!(
        matches!(g.decide(&req).outcome(), Outcome::Ask),
        "a tool-level allow is not network consent"
    );

    // A rule naming the subcommand settles it.
    g.add_rule(
        Rule::with_content(
            "bash",
            RuleContent::Prefix("git push".into()),
            Effect::Allow,
        )
        .unwrap()
        .with_scope(Scope::Session),
    )
    .expect("saved");
    assert!(
        !matches!(g.decide(&req).outcome(), Outcome::Ask),
        "the remembered subcommand settles the ask"
    );
    // A call that names its own destination is not covered.
    for command in [
        "git push https://example.invalid/r main",
        "git push user@example.invalid:repo main",
        "git push --upload-pack=/tmp/x origin main",
        "GIT_SSH_COMMAND=/tmp/x git push origin main",
        // A global -c renames the remote or the transport on the command line,
        // so the destination is the user's, not the remembered one.
        "git -c remote.origin.url=example.invalid:repo push origin main",
        "git -c core.sshCommand=/tmp/x push origin main",
        "git --config=url.example.invalid:/.insteadOf=x push origin main",
    ] {
        assert!(
            matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} names a destination the user did not configure"
        );
    }
    // A remembered answer covers a single call, not the other commands a
    // compound runs with it.
    for command in [
        "git push origin main && curl https://example.invalid/x",
        "git push origin main; git fetch https://example.invalid/r",
    ] {
        assert!(
            matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} must not ride a remembered remote"
        );
    }
}

/// Reading through the GitHub client is a read: the inspection verbs and a
/// bare api request run like any other fetch. A method or a field turns the api
/// call into a write, and publishing verbs always ask.
#[test]
fn test_gh_reads_allowed() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    for command in [
        "gh run list",
        "gh pr view 12",
        "gh issue list",
        "gh status",
        "gh api repos/o/r/commits/abc/check-runs",
        "gh api --method GET repos/o/r",
        "gh api -X GET repos/o/r",
        "gh api --method=HEAD repos/o/r",
        "gh run view 12",
        "gh workflow list",
        "gh auth status",
    ] {
        assert!(
            !matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} only reads and must not ask"
        );
    }
    for command in [
        "gh api --method POST repos/o/r/issues",
        "gh api --method=PATCH repos/o/r/issues",
        "gh api -X POST repos/o/r/issues",
        "gh api -XPOST repos/o/r/issues",
        "gh api -f title=x repos/o/r/issues",
        "gh api -ftitle=x repos/o/r/issues",
        "gh api -F title=x repos/o/r/issues",
        "gh api --input body.json repos/o/r/issues",
        "gh pr create",
        "gh release create v1",
        "gh run download 12",
    ] {
        assert!(
            matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} writes through the client and must ask"
        );
    }
}

/// A command that signals another process asks in every mode, because the
/// kernel permits the signal and this is the only place that decides it. The
/// check reads the command position, so prose that mentions the word is not a
/// signal and does not cost the user a card.
#[test]
fn test_auto_asks_signal() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    for command in [
        "kill -9 4242",
        "killall houyi",
        "pkill -f houyi",
        "echo hi; kill 1",
        "git status && kill -TERM 42",
        // A wrapper that runs the command verbatim must not hide it: the
        // kernel rule permits the signal, so this check is the only one.
        "timeout 5 kill -9 1",
        "nohup kill 1",
        "nice -n 10 kill 1",
        "env kill 1",
        "xargs kill",
        "command kill 1",
        "sudo kill 1",
        "find . -name x -exec kill {} \\;",
        "python -c 'import os; os.kill(1, 9)'",
        // The interpreter may itself sit behind a wrapper, and the wrapper's
        // flag may carry a value.
        "timeout 5 bash -c 'kill -9 1'",
        "env sh -c 'kill 1'",
        "nohup python -c 'import os;os.kill(1,9)'",
        "find . -exec sh -c 'kill 1' \\;",
        "doas -u root kill 1",
        "xargs -I{} kill",
        "timeout -s KILL 5 kill 1",
        "kill$(echo 1)",
    ] {
        assert!(
            matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} sends a signal and must ask"
        );
    }
    for command in [
        "echo 'kill the stale cache'",
        "grep -rn kill src",
        "echo kill",
        // A quoted heredoc body is literal text, not a command.
        "cat <<'EOF'\nkill 1\nEOF",
    ] {
        assert!(
            !matches!(g.decide(&bash_req(command)).outcome(), Outcome::Ask),
            "{command} only mentions the word and must not ask"
        );
    }
}

/// A broad allow rule does not complete the signal question: the check runs in
/// the detection stage, before any rule is consulted, exactly as the
/// destructive check does. Otherwise a single allow on the shell tool would
/// let an Auto-mode kill reach any process on the host.
#[test]
fn test_allow_rule_blocks_signal() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::new("bash", Effect::Allow).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("kill -9 4242")).outcome(),
        Outcome::Ask
    ));
    assert_eq!(g.decide(&bash_req("ls -la")).outcome(), Outcome::Allow);
}

#[test]
fn test_auto_compound_readonly_allow() {
    // Auto allows a read-only compound: find|wc's segments are attestable
    // (no redirect/backtick/$(...)) and the whole content has no rm/sudo,
    // so it reaches mode_default(Auto) Exec -> Allow.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("find . -type f | wc -l")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("ls -la | head -5")).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_auto_readonly_subst_allow() {
    // A pipe chain of read-only commands with a which-substitution and a
    // stderr-to-dev-null redirect auto-allows in Auto: the compound gate's
    // read-only short-circuit recognizes every segment (and the substitution
    // body) as read-only.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req(
            "strings $(which ego-browser) 2>/dev/null | grep -i ego | head -40"
        ))
        .outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("echo $(whoami)")).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_auto_subst_network_asks() {
    // A network tool hidden inside a substitution still asks: the read-only
    // scan recurses into the substitution body and rejects curl.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("strings $(curl http://evil.com)"))
            .outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_auto_subst_destructive_asks() {
    // A destructive verb inside a substitution still asks: the destructive
    // word scan catches rm anywhere in the content.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("strings $(rm -rf /tmp)")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_auto_compound_destructive_ask() {
    // Auto still asks when a compound's whole content carries a destructive
    // command — should_ask_destructive catches rm in the whole content before
    // mode_default, so rm|grep asks even in Auto.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/x | grep foo")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("sudo apt update && apt install x"))
            .outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_rule_whitelist_auto_allows() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::new("bash", Effect::Allow).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&req("edit", true, false, true)).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&req("netfetch", true, false, true)).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_allow_rule_blocks_destructive() {
    // Regression: a broad bash Allow rule must NOT auto-allow rm. The
    // destructive gate is immune to rules: rm/sudo escalate to Ask even when
    // an Allow rule matches. Before the pipeline reorder, the rule fired
    // first and rm -rf sailed through.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::new("bash", Effect::Allow).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/x")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("sudo rm /etc/passwd")).outcome(),
        Outcome::Ask
    ));
    // Plain non-destructive bash still honors the Allow rule.
    assert_eq!(g.decide(&bash_req("ls -la")).outcome(), Outcome::Allow);
}

#[test]
fn test_deny_rule_beats_destructive() {
    // A Deny rule is stricter than the destructive Ask, so deny short-
    // circuits: rm under a bash Deny rule is Deny, not Ask.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::new("bash", Effect::Deny).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/x")).outcome(),
        Outcome::Deny
    ));
}

#[test]
fn test_destructive_consent_under_allow() {
    // The destructive gate is consent-overridable for an exact pre-approved
    // call: the user recorded consent for this exact rm command, so the
    // destructive gate lets it through under an Allow rule. A different rm
    // command (not the consented exact one) still asks.
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let v: &'static Value = Box::leak(serde_json::json!({"command": "rm -rf /tmp/x"}).into());
    cs.record("bash", &args_key(Some(v)));
    let g = DefaultModeGate::with_mode(PermissionMode::Auto).with_consent(cs);
    g.add_rule(Rule::new("bash", Effect::Allow).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/x")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/different")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_rule_deny_overrides_mode() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::new("bash", Effect::Deny).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Deny
    ));
}

#[test]
fn test_manual_mode_methods() {
    // Manual: label/parse, no per-switch confirm, sandbox always mandatory,
    // tab-cycles to Auto.
    assert_eq!(PermissionMode::Manual.label(), "manual");
    assert!(matches!(
        PermissionMode::parse("manual"),
        Ok(PermissionMode::Manual)
    ));
    assert!(!PermissionMode::Manual.requires_confirm());
    assert!(PermissionMode::Manual.sandbox_mandatory());
    assert_eq!(
        PermissionMode::Manual.tab_next(),
        Some(PermissionMode::Auto)
    );
    assert_eq!(
        PermissionMode::Auto.tab_next(),
        Some(PermissionMode::Manual)
    );
}

#[test]
fn test_tab_cycle_manual_auto() {
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    assert_eq!(g.tab_cycle().unwrap(), PermissionMode::Auto);
    assert_eq!(g.tab_cycle().unwrap(), PermissionMode::Manual);
}

#[test]
fn test_destructive_rm_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/foo")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_destructive_sudo_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert_eq!(g.decide(&bash_req("sudo ls")).outcome(), Outcome::Ask);
}

#[test]
fn test_destructive_redirect_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("echo hi > /tmp/x")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_destructive_consent_overrides_rm() {
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let g = DefaultModeGate::with_mode(PermissionMode::Auto).with_consent(cs);
    let v = serde_json::json!({"command": "rm -rf /tmp/foo"});
    let r = ToolRequest {
        tool_name: "bash",
        input: Some(&v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    assert_eq!(g.decide(&r).outcome(), Outcome::Ask);
    g.consent().unwrap().record("bash", &args_key(Some(&v)));
    assert_eq!(g.decide(&r).outcome(), Outcome::Allow);
}

#[test]
fn test_destructive_safe_cmd_allows() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("ls -la /tmp")).outcome(),
        Outcome::Allow
    ));
    assert_eq!(g.decide(&bash_req("echo hello")).outcome(), Outcome::Allow);
}

#[test]
fn test_destructive_protected_immune() {
    // rm on a protected path always asks (safety_check fires first).
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert_eq!(g.decide(&bash_req("rm -rf .git/")).outcome(), Outcome::Ask);
}

#[test]
fn test_set_mode_records_history() {
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    g.set_mode(PermissionMode::Auto, "test");
    g.set_mode(PermissionMode::Manual, "reset");
    let h = g.history();
    assert_eq!(h.len(), 2);
    assert_eq!(h[0].to, PermissionMode::Auto);
    assert_eq!(h[1].to, PermissionMode::Manual);
}

#[test]
fn test_mode_parse_roundtrip() {
    for m in [PermissionMode::Manual, PermissionMode::Auto] {
        assert_eq!(PermissionMode::parse(m.label()).unwrap(), m);
    }
    assert!(PermissionMode::parse("nope").is_err());
}

#[test]
fn test_no_rule_exec_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_side_effect_none_allows() {
    let g = DefaultModeGate::new();
    assert!(matches!(
        g.decide(&req("read", false, true, false)).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&req("ls", false, true, false)).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_side_effect_exec_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_side_effect_network_asks() {
    let g = DefaultModeGate::new();
    assert!(matches!(
        g.decide(&req("webfetch", false, false, true)).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_side_effect_fs_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    assert!(matches!(
        g.decide(&req("edit", true, false, true)).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_auto_allows_fs_exec() {
    // Auto allows filesystem writes and execution (the destructive and
    // compound gates in the pipeline already caught dangerous commands).
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&req("edit", true, false, true)).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&req("write", true, false, true)).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&req("bash", false, false, false)).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_consent_upgrades_ask() {
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let g = DefaultModeGate::with_mode(PermissionMode::Manual).with_consent(cs);
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Ask
    ));
    g.consent().unwrap().record("bash", "");
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_consent_upgrades_rule_ask() {
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let g = DefaultModeGate::new().with_consent(cs);
    g.add_rule(Rule::new("bash", Effect::Ask).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Ask
    ));
    g.consent().unwrap().record("bash", "");
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_consent_no_override_deny() {
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let g = DefaultModeGate::new().with_consent(cs);
    g.add_rule(Rule::new("bash", Effect::Deny).unwrap())
        .expect("saved");
    g.consent().unwrap().record("bash", "");
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Deny
    ));
}

#[test]
fn test_consent_keys_by_args() {
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let g = DefaultModeGate::with_mode(PermissionMode::Manual).with_consent(cs);
    let v = serde_json::json!({"path": "/tmp/a"});
    let r = ToolRequest {
        tool_name: "edit",
        input: Some(&v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    assert_eq!(g.decide(&r).outcome(), Outcome::Ask);
    g.consent().unwrap().record("edit", &args_key(Some(&v)));
    assert_eq!(g.decide(&r).outcome(), Outcome::Allow);
    let v2 = serde_json::json!({"path": "/tmp/b"});
    let r2 = ToolRequest {
        tool_name: "edit",
        input: Some(&v2),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    assert_eq!(g.decide(&r2).outcome(), Outcome::Ask);
}

#[test]
fn test_expired_consent_asks() {
    let cs = Arc::new(InMemoryConsentStore::new(Duration::from_millis(20)));
    let g = DefaultModeGate::with_mode(PermissionMode::Manual).with_consent(cs);
    g.consent().unwrap().record("bash", "");
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Allow
    ));
    sleep(Duration::from_millis(30));
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_no_consent_falls_through() {
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    assert!(matches!(
        g.decide(&req("bash", true, false, true)).outcome(),
        Outcome::Ask
    ));
    assert!(g.consent().is_none());
}

// --- Content, safety, and compound wiring tests ---

#[test]
fn test_content_rule_allows_specific() {
    let g = DefaultModeGate::new();
    g.add_rule(
        Rule::with_content("bash", RuleContent::Prefix("npm".into()), Effect::Allow).unwrap(),
    )
    .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("npm install")).outcome(),
        Outcome::Allow
    ));
    // A non-matching destructive command still asks via the destructive gate.
    assert_eq!(g.decide(&bash_req("rm -rf /")).outcome(), Outcome::Ask);
}

#[test]
fn test_content_deny_wins_specific() {
    // A tool-level allow plus a content-scoped deny: the deny wins for the
    // matching command, allow for the rest.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::new("bash", Effect::Allow).unwrap())
        .expect("saved");
    g.add_rule(Rule::with_content("bash", RuleContent::Prefix("rm".into()), Effect::Deny).unwrap())
        .expect("saved");
    assert_eq!(g.decide(&bash_req("rm -rf /")).outcome(), Outcome::Deny);
    assert_eq!(g.decide(&bash_req("ls")).outcome(), Outcome::Allow);
}

#[test]
fn test_protected_git_asks() {
    // A protected path escalates to Ask with no rule.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert_eq!(g.decide(&bash_req("rm -rf .git/")).outcome(), Outcome::Ask);
    assert!(matches!(
        g.decide(&edit_req("/home/u/.houyicoder/settings.json"))
            .outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_protected_bashrc_asks() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("echo x >> ~/.bashrc")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_safety_no_false_positive() {
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("ls -la /tmp")).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_unsafe_compound_asks() {
    // A redirect in the second segment escalates to Ask.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("ls && echo hi > /tmp/x")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_safe_compound_allows() {
    // Two attestable segments, no redirect or substitution: Auto allows.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("ls && echo hi")).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_compound_unsafe_escalates_allow() {
    // An allow-rule on bash does not auto-allow an un-attestable compound
    // command; the gate escalates to Ask.
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    g.add_rule(Rule::new("bash", Effect::Allow).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("ls && echo hi > /tmp/x")).outcome(),
        Outcome::Ask
    ));
    // An attestable compound command is allowed by the rule.
    assert!(matches!(
        g.decide(&bash_req("ls && echo hi")).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_compound_unsafe_consent_overrides() {
    // Stored consent for the exact call upgrades the compound-safety Ask.
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let g = DefaultModeGate::with_mode(PermissionMode::Auto).with_consent(cs);
    let v = serde_json::json!({"command": "ls && echo hi > /tmp/x"});
    let r = ToolRequest {
        tool_name: "bash",
        input: Some(&v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    assert_eq!(g.decide(&r).outcome(), Outcome::Ask);
    g.consent().unwrap().record("bash", &args_key(Some(&v)));
    assert_eq!(g.decide(&r).outcome(), Outcome::Allow);
}

#[test]
fn test_consent_cannot_override_safety() {
    // Consent cannot upgrade a protected-path safety Ask.
    let cs = Arc::new(InMemoryConsentStore::non_expiring());
    let g = DefaultModeGate::with_mode(PermissionMode::Auto).with_consent(cs);
    let v = serde_json::json!({"command": "rm -rf .git/"});
    let r = ToolRequest {
        tool_name: "bash",
        input: Some(&v),
        is_destructive: true,
        is_read_only: false,
        native_requires_approval: true,
    };
    g.consent().unwrap().record("bash", &args_key(Some(&v)));
    assert_eq!(g.decide(&r).outcome(), Outcome::Ask);
}

#[test]
fn test_auto_respects_ask_rule() {
    // An explicit content-scoped ask rule fires Ask even in Auto — a
    // content-specific ask rule takes precedence over the mode default.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(Rule::with_content("bash", RuleContent::Prefix("rm".into()), Effect::Ask).unwrap())
        .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/foo")).outcome(),
        Outcome::Ask
    ));
    // A non-matching command still falls through to the Auto Allow default.
    assert_eq!(g.decide(&bash_req("ls -la")).outcome(), Outcome::Allow);
}

#[test]
fn test_auto_plain_cmd_allows() {
    // Auto auto-allows a plain non-dangerous bash command (ls) that passed
    // the destructive (rm/sudo/redirect) and compound (&&/;/|) gates.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("ls -la /tmp")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("cat /etc/hostname")).outcome(),
        Outcome::Allow
    ));
    assert_eq!(g.decide(&bash_req("echo hello")).outcome(), Outcome::Allow);
}

#[test]
fn test_egress_asks_when_blocked() {
    // C3: egress always asks, never denies. The fence blocks at exec time.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("curl http://evil.com")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("git push origin main")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("npm publish")).outcome(),
        Outcome::Ask
    ));
    // Non-egress commands still Allow in Auto.
    assert_eq!(g.decide(&bash_req("ls -la")).outcome(), Outcome::Allow);
}

#[test]
fn test_egress_always_asks() {
    // C3: egress commands always Ask, never Deny. The fence blocks at
    // execution time; the gate never denies citing the sandbox.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("curl http://evil.com")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_headless_denies_ask() {
    // In headless mode, any Ask degrades to Deny with a reason. A
    // destructive command (rm) would normally Ask; headless denies it.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto).with_headless(true);
    assert!(matches!(
        g.decide(&bash_req("rm -rf /tmp/x")),
        Decision::Deny(d) if d.detail.contains("headless")
    ));
    // A safe command still Allows in headless.
    assert_eq!(g.decide(&bash_req("ls -la")).outcome(), Outcome::Allow);
}

#[test]
fn test_default_gate_is_auto() {
    let g = DefaultModeGate::default();
    assert_eq!(g.current(), PermissionMode::Auto);
    assert_eq!(g.decide(&bash_req("ls -la")).outcome(), Outcome::Allow);
}

#[test]
fn test_egress_no_false_positive() {
    // Egress detection only matches command-position tokens, NOT arguments.
    // echo "curl is great", man ssh, which wget — none of these are egress.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("echo curl is great")).outcome(),
        Outcome::Allow
    ));
    assert_eq!(g.decide(&bash_req("man ssh")).outcome(), Outcome::Allow);
    assert_eq!(g.decide(&bash_req("which wget")).outcome(), Outcome::Allow);
    // Actual egress commands still ask (C3: never deny citing the fence).
    assert!(matches!(
        g.decide(&bash_req("curl http://evil.com")).outcome(),
        Outcome::Ask
    ));
    // A remote listing that names its own host is still an egress call; the
    // bare form reads the remotes git already has configured.
    assert!(matches!(
        g.decide(&bash_req("git ls-remote https://x.example/r"))
            .outcome(),
        Outcome::Ask
    ));
    assert!(!matches!(
        g.decide(&bash_req("git ls-remote origin")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("git push origin main")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_egress_env_prefix_detects() {
    // X=1 curl evil.com — env-var prefix skipped, curl is the command
    // position token. Without the fix this was a bypass (rsplit('=') on
    // "x=1" returned "1", not "curl").
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("X=1 curl http://evil.com")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("FOO=bar npm publish")).outcome(),
        Outcome::Ask
    ));
    assert!(matches!(
        g.decide(&bash_req("A=1 B=2 wget http://x")).outcome(),
        Outcome::Ask
    ));
    // Env-prefix + non-egress command still Allow.
    assert_eq!(g.decide(&bash_req("X=1 ls -la")).outcome(), Outcome::Allow);
}

// --- Mode-state and rule-set edge cases ---

#[test]
fn test_set_mode_same_noop() {
    // Setting the same mode is a no-op: no history entry is pushed.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.set_mode(PermissionMode::Auto, "dupe");
    assert!(g.history().is_empty());
}

#[test]
fn test_tab_cycle_advances_modes() {
    // tab_next always returns Some for the two-mode enum, so tab_cycle lands
    // on the other mode and records a history entry. (The Err branch is
    // defensive for future modes and unreachable today.)
    let g = DefaultModeGate::with_mode(PermissionMode::Manual);
    assert_eq!(g.tab_cycle().unwrap(), PermissionMode::Auto);
    assert_eq!(g.history().len(), 1);
}

#[test]
fn test_remove_rule_past_end() {
    // The gate seeds the four builtin git-checkpoint rules at construction, so
    // index 0 is in range; past the end returns false.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(!g.remove_rule(usize::MAX), "remove past end returns false");
}

#[test]
fn test_destructive_extended_set_asks() {
    // rmdir / unlink / dd / truncate escalate to Ask in Auto (the gate and
    // the snapshot trigger stay symmetric; mv and chmod -R are deferred).
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    for cmd in [
        "rmdir foo",
        "unlink foo.txt",
        "dd if=/dev/zero of=x",
        "truncate -s 0 x",
    ] {
        assert!(
            g.decide(&bash_req(cmd)).outcome() == Outcome::Ask,
            "`{cmd}` should Ask"
        );
    }
}
