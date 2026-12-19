//! Tests for path normalization and the stale session temporary directory
//! remap: how a link is followed to its final target, and when a path cannot
//! be resolved at all.

use std::env::temp_dir;
use std::fs::{create_dir_all, remove_dir_all, write};
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::id;

#[cfg(unix)]
use super::{BoundaryAccess, BoundaryGrant, boundary_grants_for};
use super::{
    has_missing_parent_step, normalize_tool_path, remap_stale_session_tmpdir,
    same_parent_ignoring_private,
};
use dunce::canonicalize;

/// A stale session temporary directory left by an earlier process is re-rooted
/// onto the current session's directory under the same parent.
#[test]
fn test_remap_stale_sibling() {
    let current = PathBuf::from("/tmp/hy-tmp-200-1");
    let stale = Path::new("/tmp/hy-tmp-100-1/note.txt");
    assert_eq!(
        remap_stale_session_tmpdir(stale, &current),
        Some(PathBuf::from("/tmp/hy-tmp-200-1/note.txt"))
    );
}

/// On macOS the temporary root is reached as both /var and /private/var, so a
/// stale path spelled through one and a current directory through the other
/// still remap: the comparison sets the private prefix aside.
#[test]
fn test_remap_across_private_prefix() {
    let current = PathBuf::from("/private/var/folders/xy/T/hy-tmp-200-1");
    let stale = Path::new("/var/folders/xy/T/hy-tmp-100-1/msg.txt");
    assert_eq!(
        remap_stale_session_tmpdir(stale, &current),
        Some(PathBuf::from(
            "/private/var/folders/xy/T/hy-tmp-200-1/msg.txt"
        ))
    );
}

/// A path that is not a sibling session directory is left alone.
#[test]
fn test_non_sibling_not_remapped() {
    let current = PathBuf::from("/tmp/hy-tmp-200-1");
    let other = Path::new("/elsewhere/hy-tmp-100-1/x");
    assert_eq!(remap_stale_session_tmpdir(other, &current), None);
}

/// One parent spelled with the platform's other separator still names the
/// same directory, because a rebuilt path carries the separator the platform
/// joins components with while the other side keeps the text it was written
/// with. Without normalizing, the comparison never matches on Windows.
#[test]
fn test_parent_ignores_separator() {
    assert!(same_parent_ignoring_private(
        Some(Path::new(r"\var\folders\xy\T")),
        Some(Path::new("/private/var/folders/xy/T"))
    ));
}

/// A path with a missing parent on either side cannot be a sibling, so the
/// private-prefix comparison declines instead of treating the absence as equal.
#[test]
fn test_parent_match_needs_both() {
    assert!(same_parent_ignoring_private(
        Some(Path::new("/var/x")),
        Some(Path::new("/private/var/x"))
    ));
    assert!(!same_parent_ignoring_private(
        Some(Path::new("/var/x")),
        None
    ));
    assert!(!same_parent_ignoring_private(
        None,
        Some(Path::new("/var/x"))
    ));
}

/// A scratch workspace that holds symlinks used to probe resolution, removed
/// when the guard drops. The root is canonicalized because the temporary root
/// is itself reached through a link on some hosts.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: u32) -> Self {
        let root = temp_dir().join(format!("houyi-boundary-{}-{}", id(), tag));
        create_dir_all(&root).expect("scratch root");
        Self(canonicalize(&root).expect("canonical root"))
    }

    fn root(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove_dir_all(&self.0).ok();
    }
}

/// A sibling directory under the canonical temporary root that the test never
/// creates. Using the canonical parent keeps the expected path comparable to
/// what resolution returns, and its absence is what makes the link dangle.
#[cfg(unix)]
fn external_dir(tag: u32) -> PathBuf {
    canonicalize(temp_dir())
        .expect("canonical temp root")
        .join(format!("houyi-outside-{}-{}", id(), tag))
}

/// A workspace link naming a file outside that does not exist must resolve to
/// that external path, so the boundary check sees a target outside the fence
/// and installs a capability there rather than admitting the link as in-bounds.
#[test]
#[cfg(unix)]
fn test_dangling_leaf_resolves_target() {
    let scratch = Scratch::new(line!());
    let external = external_dir(line!()).join("target.txt");
    let link = scratch.root().join("link");
    symlink(&external, &link).expect("dangling symlink");
    assert_eq!(normalize_tool_path(&link), Some(external.clone()));
    let grants = boundary_grants_for(
        "write",
        Some(&serde_json::json!({ "path": "link" })),
        scratch.root(),
        &[],
        &[],
    );
    assert_eq!(
        grants,
        vec![BoundaryGrant {
            directory: external.parent().expect("external parent").to_path_buf(),
            access: BoundaryAccess::ReadWrite,
        }]
    );
}

/// A link naming a directory outside that does not exist must resolve a path
/// through it to the external target, so a write below the link is judged
/// against the directory it would write to.
#[test]
#[cfg(unix)]
fn test_dangling_parent_resolves_target() {
    let scratch = Scratch::new(line!());
    let external = external_dir(line!());
    let link = scratch.root().join("dirlink");
    symlink(&external, &link).expect("dangling dir symlink");
    assert_eq!(
        normalize_tool_path(&scratch.root().join("dirlink/child.txt")),
        Some(external.join("child.txt"))
    );
}

/// Two links naming each other cannot be resolved to a final path. The
/// resolver returns None rather than looping, so every caller fails closed.
#[test]
#[cfg(unix)]
fn test_symlink_loop_unresolved() {
    let scratch = Scratch::new(line!());
    let a = scratch.root().join("a");
    let b = scratch.root().join("b");
    symlink(&b, &a).expect("link a");
    symlink(&a, &b).expect("link b");
    assert_eq!(normalize_tool_path(&a), None);
}

/// A path that steps through a directory that does not exist cannot be
/// resolved, because the directory component is unknowable. The resolver
/// returns None so no caller mistakes the spelling for a safe location.
#[test]
fn test_missing_parent_step_unresolved() {
    let scratch = Scratch::new(line!());
    assert_eq!(
        normalize_tool_path(&scratch.root().join("missing/../../etc/passwd")),
        None
    );
}

/// The parent-step guard rejects a traversal through a missing directory on
/// every platform, including hosts that would collapse the path text first.
#[test]
fn test_parent_step_rejected() {
    let scratch = Scratch::new(line!());
    let missing = scratch.root().join("missing/../../etc/passwd");
    assert!(has_missing_parent_step(&missing));
    let existing = scratch.root().join("present");
    create_dir_all(&existing).expect("present dir");
    assert!(!has_missing_parent_step(
        &scratch.root().join("present/../target.txt")
    ));
}

/// A parent step through a directory that exists still resolves to the
/// ancestor it names, so the guard rejects only missing ones.
#[test]
fn test_existing_parent_resolves() {
    let scratch = Scratch::new(line!());
    create_dir_all(scratch.root().join("present")).expect("present dir");
    assert_eq!(
        normalize_tool_path(&scratch.root().join("present/../target.txt")),
        Some(scratch.root().join("target.txt"))
    );
}

/// A parent step through a link is rejected rather than resolved, because the
/// textual ancestor is not the link target's parent.
#[test]
#[cfg(unix)]
fn test_symlink_parent_rejected() {
    let scratch = Scratch::new(line!());
    let present = scratch.root().join("present");
    create_dir_all(&present).expect("present dir");
    let link = scratch.root().join("dirlink");
    symlink(&present, &link).expect("dir symlink");
    assert_eq!(
        normalize_tool_path(&scratch.root().join("dirlink/../target.txt")),
        None
    );
}

/// A path that names a file as if it were a directory and then appends a
/// segment cannot be resolved, because no such child can exist under a file.
/// The resolver returns None rather than handing back a spelling that would
/// only fail later at the write, so the boundary check refuses it up front.
#[test]
fn test_file_ancestor_step_unresolved() {
    let scratch = Scratch::new(line!());
    let file = scratch.root().join("plain.txt");
    write(&file, b"x").expect("plain file");
    assert_eq!(normalize_tool_path(&file.join("child.txt")), None);
}
