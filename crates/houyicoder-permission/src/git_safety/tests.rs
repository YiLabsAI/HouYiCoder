use super::*;
use crate::shell::canonical_scan;

/// Whether the command's first git stage is a discard form this classifier
/// asks about.
fn discards(command: &str) -> bool {
    let scan = canonical_scan(command);
    let Some(stage) = scan.commands().iter().find(|stage| stage.runs("git")) else {
        return false;
    };
    let Some((sub, args)) = stage.git_subcommand() else {
        return false;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    git_discard_consent_word(sub, &args).is_some()
}

/// Shared drift vector: the commands where the conservative consent
/// matcher and the aggressive snapshot matcher MUST agree (clear-cut
/// discards). The tools snapshot git_safety tests hold an identical vector
/// and expected table; keep both in sync. Asymmetric cases (single-path
/// checkout, bare stash) live in their own crate-specific tests.
const DRIFT_VECTOR: &[&str] = &[
    "git checkout .",
    "git checkout -- file.rs",
    "git checkout -f main",
    "git checkout --force",
    "git restore file.rs",
    "git restore -w file.rs",
    "git clean -fd",
    "git clean --force",
    "git stash drop",
    "git stash clear",
    "git stash pop",
    "git branch -D feature",
    "git push --force origin main",
    "git push --force-with-lease",
    "git checkout main && git status",
    "git status",
    "git log --oneline",
    "git stash list",
    "git stash apply",
];

#[test]
fn test_drift_vector_consent_matches() {
    // Matches the tools snapshot drift test, so if either drifts the other
    // crate's test fails too. Expected: true for the 14 clear discards, false
    // for the 5 non-discards (switch + status subcommands). The safe branch
    // delete is asserted on its own below: the two gates deliberately
    // disagree on it.
    let expected = [
        true, true, true, true, true, true, true, true, true, true, true, true, true, true, false,
        false, false, false, false,
    ];
    assert_eq!(DRIFT_VECTOR.len(), expected.len());
    for (cmd, exp) in DRIFT_VECTOR.iter().zip(expected.iter()) {
        // The scan reads the command as written: the case of a flag is what
        // separates a guarded branch delete from a forced one.
        assert_eq!(discards(cmd), *exp, "consent drift on {cmd}");
    }
}

/// The bypasses that used to slip past the consent gate (review cases A,
/// C, + the --force-with-lease= nit). Each now correctly consents.
#[test]
fn test_consent_bypasses_closed() {
    for cmd in [
        "git -C /path checkout .",
        "git -c user.name=x checkout .",
        "git --work-tree /x checkout .",
        "git --git-dir=/x checkout .",
        "git restore file.rs",
        "git clean -fd",
        "git stash drop",
        "git branch -D feature",
        "git push --force origin main",
        "git push --force-with-lease=origin/main",
        "(git checkout .)",
        "{ git checkout . ; }",
        "FOO=bar git checkout .",
        "bash -c \"git checkout .\"",
    ] {
        assert!(
            should_ask_before_git("bash", cmd).is_some(),
            "{cmd} should consent (bypass closed)"
        );
    }
    // Non-discards + single-path checkout (asymmetric: consent does NOT
    // ask; the snapshot trigger in the tools crate does snapshot it).
    for cmd in [
        "git checkout main",
        "git checkout src/main.rs",
        "git status",
        "git log",
        "git stash list",
        "git stash apply",
        "git branch feature",
        "git restore --staged file.rs",
        "ls -la",
    ] {
        assert!(
            should_ask_before_git("bash", cmd).is_none(),
            "{cmd} should NOT consent"
        );
    }
}

/// The two branch-delete spellings are not the same act. Git refuses to delete
/// a branch holding unmerged work under the lowercase flag and deletes it
/// anyway under the uppercase one, so only the forced spelling discards
/// anything. Asking about the guarded spelling spends the user's attention on
/// an operation that cannot lose work.
#[test]
fn test_branch_delete_spellings_differ() {
    let ask = discards;
    assert!(
        !ask("git branch -d feature"),
        "the guarded delete asks nothing"
    );
    assert!(
        !ask("git branch --delete feature"),
        "the long guarded spelling asks nothing either"
    );
    assert!(ask("git branch -D feature"), "the forced delete asks");
    assert!(
        ask("git branch -d -f feature"),
        "force beside the guarded spelling makes it forced"
    );
    assert!(
        ask("git branch --delete --force feature"),
        "the long form of the same pair asks too"
    );
    // Reading a branch list discards nothing.
    assert!(!ask("git branch --list"));
}

/// The git global-option scan tells a call pointed at the boundary root from
/// one pointed outside it or at an arbitrary program, in every spelling git
/// accepts for each option.
#[test]
fn test_git_target_outside_root() {
    let root = Path::new("/ws");
    let outside = |command: &str| super::git_targets_outside_root(command, Some(root));
    for command in [
        "git -C /tmp/evil push origin main",
        "git -C/tmp/evil push origin main",
        "git --git-dir /tmp/evil/.git push origin main",
        "git --git-dir=/tmp/evil/.git push origin main",
        "git --work-tree /tmp/evil push origin main",
        "git --work-tree=/tmp/evil push origin main",
        "git --exec-path /tmp/evil push origin main",
        "git --exec-path=/tmp/evil push origin main",
    ] {
        assert!(outside(command), "points outside the root: {command}");
    }
    // Into the root itself, in every spelling, is still the workspace. A
    // --git-dir that names /ws/.git is the repo but not the root path, so it
    // is held fail-closed at confirm rather than trusted by path shape.
    for command in [
        "git -C /ws push origin main",
        "git -C/ws push origin main",
        "git --work-tree /ws push origin main",
        "git --work-tree=/ws push origin main",
        "git -c core.pager=cat push origin main",
        "git push origin main",
    ] {
        assert!(!outside(command), "stays inside the root: {command}");
    }
    // Without a root no directory is trusted, so a move anywhere is outside.
    assert!(super::git_targets_outside_root(
        "git -C /ws push origin main",
        None
    ));
    assert!(!super::git_targets_outside_root(
        "git push origin main",
        None
    ));
}
