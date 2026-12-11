//! What a conservative removal does to a tree this product did not create.

use std::fs;
use std::fs::write;
use std::path::Path;
use std::path::PathBuf;

use super::super::*;
use super::make_repo;
use crate::agent::worktree::identify::resolve_target;

/// The repository's own working tree is refused by the conservative verb too,
/// so a path that names it takes nothing apart.
#[test]
fn test_refuses_main_checkout() {
    let repo = make_repo("foreign-main");
    let target = resolve_target(&repo, &repo).expect("resolve the repository itself");

    let error = remove_clean_target(&repo, &target).expect_err("the main tree is not removable");

    assert!(
        matches!(error, WorktreeError::MainCheckout { .. }),
        "expected MainCheckout, got {error:?}"
    );
    assert!(repo.join(".git").exists(), "the repository is untouched");
    drop(fs::remove_dir_all(&repo));
}

/// A linked worktree Git adds under a branch the caller names, as another tool
/// would make it.
fn add_foreign(repo: &Path, branch: &str) -> PathBuf {
    let path = repo.join(format!("foreign-{branch}"));
    run_git(
        repo,
        &["worktree", "add", "-b", branch, &path.to_string_lossy()],
    )
    .expect("add a foreign worktree");
    dunce::canonicalize(&path).expect("resolve the foreign tree")
}

fn branch_exists(repo: &Path, branch: &str) -> bool {
    run_git(
        repo,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )
    .is_ok()
}

#[test]
fn test_removes_clean_foreign_tree() {
    let repo = make_repo("foreign-clean");
    let path = add_foreign(&repo, "theirs");
    let target = resolve_target(&repo, &path).expect("resolve the tree");

    remove_clean_target(&repo, &target).expect("a clean foreign tree is removed");

    assert!(!path.exists(), "the directory is gone");
    assert!(
        branch_exists(&repo, "theirs"),
        "the branch the tree was on survives the removal"
    );
    drop(fs::remove_dir_all(&repo));
}

#[test]
fn test_refuses_dirty_foreign_tree() {
    let repo = make_repo("foreign-dirty");
    let path = add_foreign(&repo, "theirs");
    write(path.join("draft.txt"), "work").expect("uncommitted file");
    let target = resolve_target(&repo, &path).expect("resolve the tree");

    match remove_clean_target(&repo, &target) {
        Err(WorktreeError::Dirty { reason, .. }) => {
            assert!(
                reason.contains("untracked"),
                "the refusal names what it holds: {reason}"
            );
        }
        other => panic!("expected a dirty refusal, got {other:?}"),
    }
    assert!(path.exists(), "the refused tree is untouched");
    assert!(
        path.join("draft.txt").exists(),
        "the uncommitted file survives the refusal"
    );
    drop(fs::remove_dir_all(&repo));
}

#[test]
fn test_refuses_unmerged_foreign_tree() {
    let repo = make_repo("foreign-unmerged");
    let path = add_foreign(&repo, "theirs");
    write(path.join("feature.txt"), "work").expect("a file to commit");
    run_git(&path, &["add", "feature.txt"]).expect("stage");
    run_git(&path, &["commit", "-m", "feature"]).expect("commit on the tree branch");
    let target = resolve_target(&repo, &path).expect("resolve the tree");

    match remove_clean_target(&repo, &target) {
        Err(WorktreeError::Dirty { reason, .. }) => {
            assert!(
                reason.contains("commit"),
                "the refusal names the unmerged commits: {reason}"
            );
        }
        other => panic!("expected an unmerged refusal, got {other:?}"),
    }
    assert!(path.exists(), "the refused tree is untouched");
    drop(fs::remove_dir_all(&repo));
}
