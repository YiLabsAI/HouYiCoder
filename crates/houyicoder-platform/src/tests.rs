//! Tests for the crate-level cross-platform helpers.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

use super::managed_config_dir;

/// The managed configuration directory is absolute and named for the
/// product on every platform.
#[test]
fn test_managed_dir_is_absolute() {
    let dir = managed_config_dir();
    assert!(
        dir.is_absolute(),
        "the managed dir is absolute: {}",
        dir.display()
    );
    assert_eq!(
        dir.file_name().and_then(|n| n.to_str()),
        Some("houyicoder"),
        "the managed dir is named for the product: {}",
        dir.display()
    );
    #[cfg(target_os = "linux")]
    assert_eq!(dir, Path::new("/etc/houyicoder"));
    #[cfg(target_os = "macos")]
    assert_eq!(dir, Path::new("/Library/Application Support/houyicoder"));
}
