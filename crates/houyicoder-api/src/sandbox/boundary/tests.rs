//! Tests for the stale session temporary directory remap.

use std::path::{Path, PathBuf};

use super::{remap_stale_session_tmpdir, same_parent_ignoring_private};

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
