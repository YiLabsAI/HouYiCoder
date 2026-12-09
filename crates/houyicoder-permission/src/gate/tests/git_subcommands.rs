use super::*;
use crate::Scope;
use crate::decision::Outcome;
use crate::rule::Effect;
use crate::rule::Rule;
use crate::rule::RuleContent;
use std::sync::Arc;

#[test]
fn test_git_subcommands_ask_default() {
    // Dangerous-but-recoverable local git history subcommands Ask by default
    // (the human checkpoint). git status / git log are not checkpoint
    // subcommands and Allow.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    for cmd in [
        "git commit -m x",
        "git rebase main",
        "git reset --hard HEAD~1",
        "git tag v1",
    ] {
        assert!(
            g.decide(&bash_req(cmd)).outcome() == Outcome::Ask,
            "`{cmd}` should Ask"
        );
    }
    for cmd in ["git status", "git log --oneline", "git diff"] {
        assert!(
            g.decide(&bash_req(cmd)).outcome() == Outcome::Allow,
            "`{cmd}` should Allow (not a checkpoint subcommand)"
        );
    }
}

#[test]
fn test_git_subcommands_off_allow() {
    // Disabling the git-checkpoint builtin rules (the /permission toggle) lets
    // git history subcommands fall through to the mode default, which Allows
    // in Auto.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.set_git_checkpoint_enabled(false);
    assert!(matches!(
        g.decide(&bash_req("git commit -m x")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("git rebase main")).outcome(),
        Outcome::Allow
    ));
}

#[test]
fn test_git_session_consent_skips() {
    // A session-scope allow rule for "git commit" shadows the builtin ask rule
    // for that subcommand this session; other git history subcommands still
    // Ask. The consent is command-level (prefix), not exact-args, so a
    // different commit message still matches.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(
        Rule::with_content(
            "bash",
            RuleContent::Prefix("git commit".into()),
            Effect::Allow,
        )
        .unwrap()
        .with_scope(Scope::Session),
    )
    .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("git commit -m anything")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("git rebase main")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_git_wrapped_interpreter_asks() {
    // A git history subcommand wrapped in an interpreter (bash -c "git commit")
    // is unwrapped and caught by the detection validator — the builtin prefix
    // rule only matches the direct form, so the wrapped form needs detection.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    assert!(matches!(
        g.decide(&bash_req("bash -c \"git commit -m x\"")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_git_allow_rule_skips() {
    // An explicit durable Allow rule for git commit shadows the builtin ask
    // (last-match wins); a different git subcommand without a matching rule
    // still Asks.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    g.add_rule(
        Rule::with_content(
            "bash",
            RuleContent::Prefix("git commit".into()),
            Effect::Allow,
        )
        .unwrap(),
    )
    .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("git commit -m x")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("git rebase main")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_consent_via_trait_arc() {
    // The server adds a session-scope allow rule through Arc<dyn ModeGate>;
    // verify the trait dispatch reaches the real rule set, not the no-op
    // default.
    let g: Arc<dyn ModeGate> = Arc::new(DefaultModeGate::with_mode(PermissionMode::Auto));
    g.add_rule(
        Rule::with_content(
            "bash",
            RuleContent::Prefix("git commit".into()),
            Effect::Allow,
        )
        .unwrap()
        .with_scope(Scope::Session),
    )
    .expect("saved");
    assert!(matches!(
        g.decide(&bash_req("git commit -m anything")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("git rebase main")).outcome(),
        Outcome::Ask
    ));
}

#[test]
fn test_git_discard_forms_ask() {
    // Working-tree / history discards Ask in Auto (the recoverable-undo
    // snapshot fires before the command runs, then the human checkpoint
    // gates it). A bare git checkout <branch> switch is NOT a discard.
    let g = DefaultModeGate::with_mode(PermissionMode::Auto);
    for cmd in [
        "git checkout .",
        "git checkout -- file.rs",
        "git checkout -f main",
        "git restore file.rs",
        "git clean -fd",
        "git stash drop",
        "git branch -D feature",
        "git push --force origin main",
    ] {
        assert!(
            g.decide(&bash_req(cmd)).outcome() == Outcome::Ask,
            "{cmd} should Ask (discard form)"
        );
    }
    // Switches + non-destructive subcommands Allow.
    for cmd in ["git checkout main", "git switch feature", "git status"] {
        assert!(
            g.decide(&bash_req(cmd)).outcome() == Outcome::Allow,
            "{cmd} should Allow (not a discard)"
        );
    }
    // stash apply / list, branch create, restore --staged-only are NOT discards.
    assert!(matches!(
        g.decide(&bash_req("git stash apply")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("git stash list")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("git branch feature")).outcome(),
        Outcome::Allow
    ));
    assert!(matches!(
        g.decide(&bash_req("git restore --staged file.rs"))
            .outcome(),
        Outcome::Allow
    ));
}

/// A git reset that only restores paths in the index rewrites nothing a
/// reflog could not, so the checkpoint validator does not treat it as
/// history-moving. A reset that moves the pointer, by --hard, --soft,
/// --merge, --keep, or to a revision with no path, still asks. Builtin ask
/// rules are omitted so this exercises the validator, not the seeded
/// git-reset rule.
#[test]
fn test_git_reset_unstage_allows() {
    let g = DefaultModeGate::new_without_builtins();
    g.set_mode(PermissionMode::Auto, "test");
    for cmd in [
        "git reset -q HEAD src/main.rs",
        "git reset HEAD src/main.rs",
        "git reset --mixed HEAD src/main.rs",
        "git reset -- src/main.rs",
        "git reset origin/main src/main.rs",
    ] {
        assert!(
            matches!(g.decide(&bash_req(cmd)).outcome(), Outcome::Allow),
            "a path restore runs without a prompt: {cmd}"
        );
    }
    for cmd in [
        "git reset --hard HEAD~1",
        "git reset --soft HEAD~1",
        "git reset --merge",
        "git reset HEAD~1",
        "git reset",
    ] {
        assert!(
            matches!(g.decide(&bash_req(cmd)).outcome(), Outcome::Ask),
            "a reset that moves the pointer still asks: {cmd}"
        );
    }
}
