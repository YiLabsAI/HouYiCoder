//! The local state a session keeps beside the workspace stays out of the
//! user's version control status, while the settings meant to be shared stay
//! visible.

#![expect(
    clippy::disallowed_methods,
    reason = "test fixture: the behavior under test is a real repository"
)]

use houyicoder_service::composition::exclude_local_state;
use std::env::temp_dir;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::id;

fn temp_repo(tag: &str) -> (PathBuf, PathBuf) {
    let dir = temp_dir().join(format!("houyi-exclude-it-{tag}-{}", id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).expect("mkdir");
    // Isolate the fixture from the developer's global and system ignore
    // configuration so the status it asserts is the repository's own. The
    // global config lives outside the repo so it never shows as untracked.
    let global = temp_dir().join(format!("houyi-exclude-global-{tag}-{}", id()));
    fs::write(&global, "").unwrap();
    let status = Command::new("git")
        .arg("-C")
        .arg(&dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &global)
        .args(["init", "-q"])
        .status()
        .expect("repository init");
    assert!(status.success(), "repository init failed");
    (dir, global)
}

fn git_status(repo: &Path, global: &Path) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", global)
        .args(["status", "--porcelain"])
        .output()
        .expect("status");
    assert!(out.status.success(), "status failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The directories, lock files, and local settings the host creates are
/// invisible, and the settings meant to be committed still show up.
#[test]
fn test_local_state_hidden() {
    let (repo, global) = temp_repo("state");
    let local = repo.join(".houyicoder");
    for dir in ["worktrees/one", "worktree-state", "memory", "snapshots"] {
        fs::create_dir_all(local.join(dir)).unwrap();
    }
    fs::write(local.join("settings.local.json"), "{}").unwrap();
    fs::write(local.join("settings.local.json.lock"), "").unwrap();
    fs::write(local.join(".permissions.local.json.lock"), "").unwrap();
    fs::write(local.join("debug.log"), "").unwrap();

    exclude_local_state(&repo).expect("exclude");

    let status = git_status(&repo, &global);
    assert_eq!(status, "", "local state must not appear: {status}");

    // A file meant to be shared still shows up.
    fs::write(local.join("settings.json"), "{}").unwrap();
    let status = git_status(&repo, &global);
    assert!(
        status.contains(".houyicoder"),
        "a shared settings file must stay visible: {status}"
    );
    fs::remove_dir_all(&repo).ok();
}

/// Calling again after user edits changes nothing.
#[test]
fn test_repeated_call_keeps_exclude() {
    let (repo, _global) = temp_repo("idempotent");
    exclude_local_state(&repo).expect("first");
    let path = repo.join(".git").join("info").join("exclude");
    let first = fs::read_to_string(&path).unwrap();
    exclude_local_state(&repo).expect("second");
    assert_eq!(first, fs::read_to_string(&path).unwrap());
    fs::remove_dir_all(&repo).ok();
}
