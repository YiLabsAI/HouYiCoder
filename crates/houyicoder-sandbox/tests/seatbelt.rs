//! Integration tests for the macOS Seatbelt sandbox backend. These run real
//! sandbox-exec commands, so they live outside the unit suite and are gated
//! to macOS. Run with: make test integration.

#![cfg(target_os = "macos")]

use crate::consistency::can_bind_own_fence;
use houyicoder_api::sandbox::SandboxSession;
use houyicoder_api::skill::grant::is_denied;
use houyicoder_sandbox::MacSeatbeltSession;
use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all, remove_file};
use std::path::Path;
use std::process::{Command, id};
use std::sync::atomic::{AtomicU64, Ordering};

#[tokio::test]
async fn test_seatbelt_runs_echo() {
    if !can_bind_own_fence() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let s = MacSeatbeltSession::new().unwrap();
    let r = s.exec("echo hello").await.unwrap();
    assert_eq!(r.stdout.trim(), "hello");
    assert!(r.is_success(), "stderr: {}", r.stderr);
}

#[tokio::test]
async fn test_seatbelt_writes() {
    if !can_bind_own_fence() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let s = MacSeatbeltSession::new().unwrap();
    let r = s.exec("printf 'world' > out.txt").await.unwrap();
    assert!(r.is_success(), "stderr: {}", r.stderr);
    let bytes = s.read_file("out.txt", 64).await.unwrap();
    assert_eq!(String::from_utf8(bytes).unwrap(), "world");
    assert!(s.path_exists("out.txt").await.unwrap());
}

#[tokio::test]
async fn test_seatbelt_denies_escape() {
    if !can_bind_own_fence() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    // Writing to /etc must be refused by the kernel fence. Assert by file
    // existence (the probe must NOT be created) rather than by the shell's
    // exit code: zsh inside the sandbox's eval wrapper does not reliably set
    // a non-zero $? on a redirect failure, so checking stdout for "exit=1"
    // is fragile. The security property is "the file was not created".
    let s = MacSeatbeltSession::new().unwrap();
    let probe = "/etc/houyicoder-escape-probe";
    remove_file(probe).ok();
    s.exec(&format!("printf x > {probe}")).await.ok();
    assert!(
        !Path::new(probe).exists(),
        "the fence must refuse the write to /etc — the probe file must not exist"
    );
    // Positive control: a write INSIDE the workspace succeeds (the deny is
    // path-scoped, not a blanket write-deny). Without this the refuse is
    // indistinguishable from writes never working at all.
    let inside = s.exec("printf ok > escape-probe-inside").await.unwrap();
    assert!(
        inside.is_success(),
        "a workspace write must succeed (positive control): {inside:?}"
    );
    assert!(
        s.path_exists("escape-probe-inside").await.unwrap(),
        "the workspace file must exist (positive control)"
    );
}

#[tokio::test]
async fn test_list_dir_path() {
    if !can_bind_own_fence() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    let s = MacSeatbeltSession::new().unwrap();
    s.exec("mkdir -p sub && printf a > sub/f").await.unwrap();
    let entries = s.list_dir("sub").await.unwrap();
    assert!(entries.iter().any(|e| e.name == "f"));
    assert!(s.path_exists("sub/f").await.unwrap());
    assert!(!s.path_exists("nope").await.unwrap());
}

#[test]
fn test_discover_authorizable_ok() {
    let s = MacSeatbeltSession::new().unwrap();
    let authorizable = s.discover_authorizable();
    assert!(authorizable.iter().all(|s| !is_denied(s)));
}

#[tokio::test]
#[expect(clippy::disallowed_methods, reason = "test scaffolding git init")]
async fn test_worktree_fence_round_trip() {
    if !can_bind_own_fence() {
        eprintln!("skipped: already inside a sandbox, cannot bind another");
        return;
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = temp_dir().join(format!(
        "houyi-restrict-state-{}-{}",
        id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    create_dir_all(&parent).expect("mkdir parent");
    let repo = parent.join("repo");
    create_dir_all(&repo).expect("mkdir repo");
    let run = |args: &[&str]| Command::new("git").arg("-C").arg(&repo).args(args).status();
    assert!(run(&["init", "-q"]).unwrap().success(), "git init");
    let _ = run(&["config", "user.email", "t@x"]).unwrap();
    let _ = run(&["config", "user.name", "t"]).unwrap();
    assert!(
        run(&["commit", "--allow-empty", "-m", "init", "-q"])
            .unwrap()
            .success(),
        "init commit"
    );
    let wt = repo
        .join(".houyicoder")
        .join("worktrees")
        .join("test-restrict");
    create_dir_all(wt.parent().unwrap()).expect("mkdir worktree parent");
    assert!(
        run(&["worktree", "add", &wt.to_string_lossy(), "-q"])
            .unwrap()
            .success(),
        "worktree add"
    );
    let s = MacSeatbeltSession::new_in_cwd(&repo).expect("session");
    assert_eq!(s.active_exec_count(), 0, "no active exec at rest");
    let guard = s
        .restrict_to_worktree(&wt, &repo.join(".git"))
        .expect("the fence moves to the worktree");
    assert_eq!(
        s.workspace_root().as_ref(),
        wt.canonicalize().unwrap().as_path()
    );
    let commit = s
        .exec("git commit --allow-empty -m restricted-fence-commit")
        .await
        .expect("exec");
    assert!(
        commit.is_success(),
        "the moved fence plus the .git allow-back lets git commit work: {commit:?}"
    );
    guard.restore().expect("restore");
    assert_eq!(
        s.workspace_root().as_ref(),
        repo.canonicalize().unwrap().as_path()
    );
    remove_dir_all(&parent).ok();
}
