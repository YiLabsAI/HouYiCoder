//! Path resolution at the fence boundary: a link is followed to the file it
//! names, and a path that cannot be resolved is refused rather than admitted
//! as the spelling the caller supplied.

use super::super::*;
use houyicoder_api::sandbox::SandboxSession;
use houyicoder_context::SandboxError;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::read;
use std::fs::remove_dir_all;
use std::fs::remove_file;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::id;

/// A scratch workspace the session fences, removed when the guard drops.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: u32) -> Self {
        let root = temp_dir().join(format!("houyi-resolve-{}-{}", id(), tag));
        create_dir_all(&root).expect("scratch root");
        Self(dunce::canonicalize(&root).expect("canonical root"))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove_dir_all(&self.0).ok();
    }
}

/// A workspace link naming a file outside that does not exist must be refused:
/// the write would create the external file through the link, so resolution
/// names the external target and the boundary check rejects it. The external
/// target stays absent, which proves no bytes were written there.
#[tokio::test]
#[cfg(unix)]
async fn test_dangling_link_write_refused() {
    let scratch = Scratch::new(line!());
    let external = dunce::canonicalize(temp_dir())
        .expect("canonical temp root")
        .join(format!("houyi-resolve-target-{}-{}.txt", id(), line!()));
    let link = scratch.0.join("notes.md");
    symlink(&external, &link).expect("dangling symlink");
    let session = MacSeatbeltSession::new_in_cwd(&scratch.0).expect("session");
    let result = session.write_file("notes.md", b"planted".to_vec()).await;
    assert!(
        matches!(result, Err(SandboxError::PathTraversal(_))),
        "a write through a dangling external link must be refused: {result:?}"
    );
    assert!(
        !external.exists(),
        "the refused write must not create the external target"
    );
}

/// A path that steps through a directory that does not exist cannot be
/// resolved, so a write to it is refused instead of going wherever the
/// traversal happens to point.
#[test]
fn test_unresolvable_path_refused() {
    let scratch = Scratch::new(line!());
    let session = MacSeatbeltSession::new_in_cwd(&scratch.0).expect("session");
    let result = session.resolve_write("missing/../../outside.txt");
    assert!(
        matches!(result, Err(SandboxError::PathTraversal(_))),
        "an unresolvable path must be refused: {result:?}"
    );
}

/// The profile opens the shared temp root for reads and writes, and the
/// resolver admits the same paths: a structured read or write under /tmp
/// reaches the file instead of failing as an escape.
#[test]
fn test_shared_temp_admitted() {
    let scratch = Scratch::new(line!());
    let session = MacSeatbeltSession::new_in_cwd(&scratch.0).expect("session");
    let name = format!("houyi-resolve-shared-{}-{}.txt", id(), line!());
    let path = format!("/tmp/{name}");
    let read = session.resolve(&path).expect("shared temp read admitted");
    let write = session
        .resolve_write(&path)
        .expect("shared temp write admitted");
    assert!(
        read.ends_with(&name),
        "the resolved path keeps the file name: {}",
        read.display()
    );
    assert_eq!(read, write, "read and write resolve to the same file");
}

/// Entries in the shared temp root that another process owns stay refused for
/// writes, matching the kernel profile deny, while remaining readable.
#[test]
fn test_guarded_temp_refused() {
    let scratch = Scratch::new(line!());
    let session = MacSeatbeltSession::new_in_cwd(&scratch.0).expect("session");
    let guarded = "/tmp/ssh-agent-probe.sock";
    let write = session.resolve_write(guarded);
    assert!(
        matches!(write, Err(SandboxError::PathTraversal(_))),
        "a guarded shared temp entry must refuse the write: {write:?}"
    );
    assert!(
        session.resolve(guarded).is_ok(),
        "the same entry stays addressable for reads"
    );
}

/// A file written into the session's own temporary directory resolves and
/// lands on disk without any grant step: the fence owns that directory.
#[tokio::test]
async fn test_session_tmpdir_admitted() {
    let scratch = Scratch::new(line!());
    let session = MacSeatbeltSession::new_in_cwd(&scratch.0).expect("session");
    let name = format!("session-tmp-{}-{}.txt", id(), line!());
    let target = session.tmpdir().join(&name);
    let resolved = session
        .resolve_write(&target.to_string_lossy())
        .expect("session tmpdir write admitted");
    assert_eq!(resolved, target, "the session tmpdir path resolves itself");
    session
        .write_file(&target.to_string_lossy(), b"ok".to_vec())
        .await
        .expect("the write lands in the session tmpdir");
    assert_eq!(
        read(&target).expect("the file exists"),
        b"ok",
        "the bytes reach the session tmpdir"
    );
    remove_file(&target).ok();
}
