//! Tests for this module.

use super::*;
use std::path::PathBuf;
use std::process::id;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("houyi-exclude-{tag}-{}", id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn excluded_lines(workspace: &Path) -> String {
    fs::read_to_string(workspace.join(".git").join("info").join("exclude"))
        .expect("info/exclude written")
}

/// Every local-state pattern lands in info/exclude, and content a user
/// already put there survives.
#[test]
fn test_exclude_appends_patterns() {
    let ws = temp_dir("append");
    fs::create_dir_all(ws.join(".git").join("info")).unwrap();
    let exclude = ws.join(".git").join("info").join("exclude");
    fs::write(&exclude, "# mine\nbuild/\n").unwrap();

    exclude_local_state(&ws).expect("exclude");

    let body = excluded_lines(&ws);
    assert!(body.starts_with("# mine\nbuild/\n"), "kept: {body}");
    for pattern in LOCAL_STATE_PATTERNS {
        assert_eq!(
            body.lines().filter(|line| line == pattern).count(),
            1,
            "pattern {pattern} appears once in: {body}"
        );
    }
    drop(fs::remove_dir_all(&ws));
}

/// A second call adds nothing.
#[test]
fn test_exclude_is_idempotent() {
    let ws = temp_dir("idempotent");
    fs::create_dir_all(ws.join(".git")).unwrap();
    exclude_local_state(&ws).expect("first");
    let first = excluded_lines(&ws);
    exclude_local_state(&ws).expect("second");
    assert_eq!(first, excluded_lines(&ws));
    drop(fs::remove_dir_all(&ws));
}

/// A linked worktree's .git file names a per-worktree directory; the shared
/// directory it points at is where info/exclude lives.
#[test]
fn test_worktree_uses_common_dir() {
    let main = temp_dir("common");
    let git_dir = main.join(".git").join("worktrees").join("linked");
    fs::create_dir_all(&git_dir).unwrap();
    fs::create_dir_all(main.join(".git")).unwrap();
    fs::write(git_dir.join("commondir"), "../..\n").unwrap();

    let ws = main.join("linked");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join(".git"), format!("gitdir: {}\n", git_dir.display())).unwrap();

    exclude_local_state(&ws).expect("exclude");

    let body = fs::read_to_string(main.join(".git").join("info").join("exclude"))
        .expect("shared exclude written");
    for pattern in LOCAL_STATE_PATTERNS {
        assert!(body.contains(pattern), "{pattern} in {body}");
    }
    assert!(
        !git_dir.join("info").join("exclude").exists(),
        "the per-worktree directory must not own the shared exclude"
    );
    drop(fs::remove_dir_all(&main));
}

/// A directory that is not a Git work tree has no status to keep clean.
#[test]
fn test_no_git_is_noop() {
    let ws = temp_dir("nogit");
    exclude_local_state(&ws).expect("noop");
    assert!(!ws.join(".git").exists());
    drop(fs::remove_dir_all(&ws));
}

/// Content without a trailing newline is not merged with the first pattern.
#[test]
fn test_exclude_separates_unterminated_line() {
    let ws = temp_dir("unterminated");
    fs::create_dir_all(ws.join(".git").join("info")).unwrap();
    fs::write(ws.join(".git").join("info").join("exclude"), "# mine").unwrap();

    exclude_local_state(&ws).expect("exclude");

    let body = excluded_lines(&ws);
    assert!(
        body.contains("# mine\n.houyicoder/worktrees/"),
        "the pattern starts on its own line: {body}"
    );
    drop(fs::remove_dir_all(&ws));
}

/// A read error other than a missing file reaches the caller rather than
/// being treated as an empty exclude.
#[test]
fn test_exclude_reports_read_error() {
    let ws = temp_dir("read-error");
    fs::create_dir_all(ws.join(".git").join("info").join("exclude")).unwrap();

    let error = exclude_local_state(&ws).expect_err("a directory in place of the file is an error");
    assert_ne!(
        error.kind(),
        std::io::ErrorKind::NotFound,
        "a missing file is the empty case; this path holds a directory"
    );
    drop(fs::remove_dir_all(&ws));
}

/// The info directory is created when the repository has none yet.
#[test]
fn test_exclude_creates_info_dir() {
    let ws = temp_dir("info-dir");
    fs::create_dir_all(ws.join(".git")).unwrap();

    exclude_local_state(&ws).expect("exclude");

    let body = excluded_lines(&ws);
    assert!(body.contains(".houyicoder/worktrees/"), "{body}");
    drop(fs::remove_dir_all(&ws));
}
