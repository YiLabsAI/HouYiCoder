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
use super::remove_leftover;

/// A leftover directory holding the control-plane settings file a sandboxed
/// delete leaves behind, and nothing else.
fn settings_only_leftover(repo: &Path, outer: &str, name: &str) -> PathBuf {
    let leftover = repo.join(outer).join("worktrees").join(name);
    let control = leftover.join(outer);
    fs::create_dir_all(&control).expect("control dir");
    write(control.join("settings.json"), "{}").expect("settings file");
    leftover
}

#[test]
fn test_sweeps_settings_only_leftover() {
    let repo = make_repo("leftover-sweep");
    let leftover = settings_only_leftover(&repo, ".claude", "slot");
    let canonical = dunce::canonicalize(&leftover).expect("resolved before sweeping");
    let removed =
        remove_leftover(&repo, &leftover, false).expect("a settings-only leftover sweeps");
    assert_eq!(removed, canonical);
    assert!(!leftover.exists(), "the leftover directory is gone");
}

#[test]
fn test_sweeps_empty_leftover() {
    let repo = make_repo("leftover-empty");
    let leftover = repo.join(".houyicoder").join("worktrees").join("empty");
    fs::create_dir_all(&leftover).expect("empty leftover");
    remove_leftover(&repo, &leftover, false).expect("an empty leftover sweeps");
    assert!(!leftover.exists(), "the empty leftover is gone");
}

#[test]
fn test_refuses_leftover_holding_work() {
    let repo = make_repo("leftover-work");
    let leftover = settings_only_leftover(&repo, ".claude", "slot");
    write(leftover.join("notes.txt"), "work").expect("stray file");
    match remove_leftover(&repo, &leftover, false) {
        Err(WorktreeError::LeftoverNotEmpty { reason, .. }) => {
            assert!(
                reason.contains("notes.txt"),
                "the refusal names the entry that stopped it: {reason}"
            );
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(leftover.exists(), "the refused leftover is untouched");
    assert!(
        leftover.join("notes.txt").exists(),
        "its work survives the refusal"
    );
}

#[test]
fn test_refuses_nested_work() {
    let repo = make_repo("leftover-nested");
    let leftover = settings_only_leftover(&repo, ".houyicoder", "slot");
    let nested = leftover.join(".houyicoder").join("drafts");
    fs::create_dir_all(&nested).expect("nested dir");
    write(nested.join("real.txt"), "work").expect("nested file");
    assert!(
        matches!(
            remove_leftover(&repo, &leftover, false),
            Err(WorktreeError::LeftoverNotEmpty { .. })
        ),
        "a settings file does not excuse work nested beside it"
    );
    assert!(leftover.exists(), "the refused leftover is untouched");
}

#[test]
fn test_discard_removes_work() {
    let repo = make_repo("leftover-discard");
    let leftover = settings_only_leftover(&repo, ".claude", "slot");
    write(leftover.join("notes.txt"), "work").expect("stray file");
    remove_leftover(&repo, &leftover, true).expect("discard sweeps what it holds");
    assert!(!leftover.exists(), "the discarded leftover is gone");
}

#[test]
fn test_refuses_listed_worktree() {
    let repo = make_repo("leftover-listed");
    let path = repo.join(".claude").join("worktrees").join("live");
    run_git(
        &repo,
        &["worktree", "add", "-b", "feat", &path.to_string_lossy()],
    )
    .expect("add a listed worktree");
    assert!(
        matches!(
            remove_leftover(&repo, &path, false),
            Err(WorktreeError::NotLeftover { .. })
        ),
        "a worktree Git still lists is removed by a session, not the sweep"
    );
    assert!(path.exists(), "the listed worktree is untouched");
}

#[test]
fn test_refuses_path_outside_slot() {
    let repo = make_repo("leftover-outside");
    let elsewhere = repo.join("src").join("not-a-slot");
    fs::create_dir_all(&elsewhere).expect("dir");
    assert!(
        matches!(
            remove_leftover(&repo, &elsewhere, false),
            Err(WorktreeError::NotLeftover { .. })
        ),
        "a directory that is not a worktree slot is never swept"
    );
    assert!(elsewhere.exists(), "the directory is untouched");
}

#[cfg(unix)]
#[test]
fn test_refuses_linked_slot() {
    let repo = make_repo("leftover-link");
    // The target is outside the repository, so a safe sweep must refuse rather
    // than follow the linked slot out of the tree it was asked to clean.
    let outside = repo
        .join("..")
        .join(format!("leftover-link-target-{}", id()));
    drop(fs::remove_dir_all(&outside));
    fs::create_dir_all(&outside).expect("target dir");
    let slot = repo.join(".claude").join("worktrees");
    fs::create_dir_all(slot.parent().expect("slot parent")).expect("outer dir");
    symlink(&outside, &slot).expect("link the slot");
    let leftover = slot.join("inside");
    fs::create_dir_all(&leftover).expect("leftover under the link");
    let refused = matches!(
        remove_leftover(&repo, &leftover, false),
        Err(WorktreeError::NotLeftover { .. })
    );
    assert!(
        refused,
        "a slot that resolves outside the repository is not swept through"
    );
    assert!(leftover.exists(), "the linked target is untouched");
    drop(fs::remove_dir_all(&outside));
}
