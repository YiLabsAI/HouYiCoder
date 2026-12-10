//! What the sweep takes apart and what it refuses to.

use std::fs;
use std::fs::write;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::id;

use super::super::session::WorktreeError;
use super::super::session::run_git;
use super::super::test_support::make_repo;
use super::remove_residual;

/// A shell slot directory with the control-plane settings file a sandboxed
/// delete leaves behind, and nothing else.
fn settings_only_shell(repo: &Path, outer: &str, name: &str) -> PathBuf {
    let shell = repo.join(outer).join("worktrees").join(name);
    let control = shell.join(outer);
    fs::create_dir_all(&control).expect("control dir");
    write(control.join("settings.json"), "{}").expect("settings file");
    shell
}

#[test]
fn test_sweeps_settings_only_shell() {
    let repo = make_repo("residual-sweep");
    let shell = settings_only_shell(&repo, ".claude", "shell");
    let canonical = dunce::canonicalize(&shell).expect("resolved before sweeping");
    let removed = remove_residual(&repo, &shell, false).expect("a settings-only shell sweeps");
    assert_eq!(removed, canonical);
    assert!(!shell.exists(), "the shell directory is gone");
}

#[test]
fn test_sweeps_empty_shell() {
    let repo = make_repo("residual-empty");
    let shell = repo.join(".houyicoder").join("worktrees").join("empty");
    fs::create_dir_all(&shell).expect("empty shell");
    remove_residual(&repo, &shell, false).expect("an empty shell sweeps");
    assert!(!shell.exists(), "the empty shell is gone");
}

#[test]
fn test_refuses_shell_holding_work() {
    let repo = make_repo("residual-work");
    let shell = settings_only_shell(&repo, ".claude", "shell");
    write(shell.join("notes.txt"), "work").expect("stray file");
    match remove_residual(&repo, &shell, false) {
        Err(WorktreeError::ResidualNotEmpty { reason, .. }) => {
            assert!(
                reason.contains("notes.txt"),
                "the refusal names the entry that stopped it: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(shell.exists(), "the refused shell is untouched");
    assert!(
        shell.join("notes.txt").exists(),
        "its work survives the refusal"
    );
}

#[test]
fn test_refuses_nested_work() {
    let repo = make_repo("residual-nested");
    let shell = settings_only_shell(&repo, ".houyicoder", "shell");
    let nested = shell.join(".houyicoder").join("drafts");
    fs::create_dir_all(&nested).expect("nested dir");
    write(nested.join("real.txt"), "work").expect("nested file");
    assert!(
        matches!(
            remove_residual(&repo, &shell, false),
            Err(WorktreeError::ResidualNotEmpty { .. })
        ),
        "a settings file does not excuse work nested beside it"
    );
    assert!(shell.exists(), "the refused shell is untouched");
}

#[test]
fn test_discard_removes_work() {
    let repo = make_repo("residual-discard");
    let shell = settings_only_shell(&repo, ".claude", "shell");
    write(shell.join("notes.txt"), "work").expect("stray file");
    remove_residual(&repo, &shell, true).expect("discard sweeps what it holds");
    assert!(!shell.exists(), "the discarded shell is gone");
}

#[test]
fn test_refuses_listed_worktree() {
    let repo = make_repo("residual-listed");
    let path = repo.join(".claude").join("worktrees").join("live");
    run_git(
        &repo,
        &["worktree", "add", "-b", "feat", &path.to_string_lossy()],
    )
    .expect("add a listed worktree");
    assert!(
        matches!(
            remove_residual(&repo, &path, false),
            Err(WorktreeError::NotResidual { .. })
        ),
        "a worktree Git still lists is removed by a session, not the sweep"
    );
    assert!(path.exists(), "the listed worktree is untouched");
}

#[test]
fn test_refuses_path_outside_slot() {
    let repo = make_repo("residual-outside");
    let elsewhere = repo.join("src").join("not-a-slot");
    fs::create_dir_all(&elsewhere).expect("dir");
    assert!(
        matches!(
            remove_residual(&repo, &elsewhere, false),
            Err(WorktreeError::NotResidual { .. })
        ),
        "a directory that is not a worktree slot is never swept"
    );
    assert!(elsewhere.exists(), "the directory is untouched");
}

#[cfg(unix)]
#[test]
fn test_refuses_linked_slot() {
    let repo = make_repo("residual-link");
    // The target is outside the repository, so a safe sweep must refuse rather
    // than follow the linked slot out of the tree it was asked to clean.
    let outside = repo
        .join("..")
        .join(format!("residual-link-target-{}", id()));
    drop(fs::remove_dir_all(&outside));
    fs::create_dir_all(&outside).expect("target dir");
    let slot = repo.join(".claude").join("worktrees");
    fs::create_dir_all(slot.parent().expect("slot parent")).expect("outer dir");
    symlink(&outside, &slot).expect("link the slot");
    let shell = slot.join("inside");
    fs::create_dir_all(&shell).expect("shell under the link");
    let refused = matches!(
        remove_residual(&repo, &shell, false),
        Err(WorktreeError::NotResidual { .. })
    );
    assert!(
        refused,
        "a slot that resolves outside the repository is not swept through"
    );
    assert!(shell.exists(), "the linked target is untouched");
    drop(fs::remove_dir_all(&outside));
}
