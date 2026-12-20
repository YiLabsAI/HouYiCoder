//! A throwaway git repository for the worktree tests.
//!
//! One template repository is built once per host temp directory and shared
//! across test processes; each test takes a file copy of it instead of running
//! four git commands. Process creation is the expensive part of the fixture on
//! hosts where it is slow, and it cost more than the code under test in every
//! one of these tests.

use std::env::temp_dir;
use std::fmt::Display;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::id;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

/// The template: an empty commit on the default branch, with the identity the
/// fixture's commits use.
///
/// One template lives for the test binary's lifetime, so a run leaves one
/// directory in the temp root for the OS to reap rather than one per test.
/// The repository is built with no template directory of its own: a
/// developer's global git template can carry hooks and symlinks, and a copy
/// of those would either fail the file copy or run in every fixture.
fn template() -> &'static Path {
    static TEMPLATE: OnceLock<PathBuf> = OnceLock::new();
    TEMPLATE.get_or_init(|| {
        let dir = temp_dir().join("houyi-wt-template-shared");
        let ready = dir.join(".git").join(".ready");
        let head = dir.join(".git").join("HEAD");
        if !ready.exists() || !head.exists() {
            let tmp = temp_dir().join(format!("houyi-wt-template-tmp-{}", id()));
            drop(fs::remove_dir_all(&tmp));
            fs::create_dir_all(&tmp).expect("create the template dir");
            for args in [
                ["-c", "init.templateDir=", "init", "-q"].as_slice(),
                ["config", "user.email", "t@x"].as_slice(),
                ["config", "user.name", "t"].as_slice(),
                ["commit", "--allow-empty", "-m", "init", "-q"].as_slice(),
            ] {
                git(&tmp, args);
            }
            drop(fs::write(tmp.join(".git").join(".ready"), b"ok"));
            if dir.exists() && (!ready.exists() || !head.exists()) {
                let stale = temp_dir().join(format!("houyi-wt-template-stale-{}", id()));
                drop(fs::remove_dir_all(&stale));
                if fs::rename(&dir, &stale).is_ok() {
                    drop(fs::remove_dir_all(&stale));
                }
            }
            if fs::rename(&tmp, &dir).is_err() {
                drop(fs::remove_dir_all(&tmp));
            }
        }
        dir
    })
}

/// A fresh repository for one test: a copy of the template, so the test owns
/// its working tree, index, and refs.
pub(crate) fn make_repo(tag: impl Display) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = temp_dir().join(format!("houyi-wt-{tag}-{}-{n}", id()));
    drop(fs::remove_dir_all(&dir));
    copy_tree(template(), &dir);
    dir
}

/// Copy a directory tree. The template holds only small files, so a plain
/// recursive copy is faster than any spawn and needs no extra dependency.
/// A file that vanishes between the directory listing and the copy is
/// skipped rather than failing: a CI runner's temp cleanup or a git
/// housekeeping pass can remove a packed object between the two calls, and
/// the fixture only needs the working tree and the refs the copy carries.
fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("create the copy dir");
    for entry in fs::read_dir(from).expect("read the template") {
        let entry = entry.expect("template entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("template file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            match fs::copy(entry.path(), &target) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => panic!("copy a template file: {error}"),
            }
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test scaffolding, not an engine spawn"
)]
fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}
