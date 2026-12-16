//! Tests for the crate-level cross-platform helpers.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;

use super::{HostOs, host_os, managed_config_dir};

/// The reported host family matches the target the test was built for.
#[test]
fn test_host_os_matches_target() {
    #[cfg(target_os = "macos")]
    assert_eq!(host_os(), HostOs::MacOs);
    #[cfg(target_os = "linux")]
    assert_eq!(host_os(), HostOs::Linux);
    #[cfg(target_os = "windows")]
    assert_eq!(host_os(), HostOs::Windows);
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    assert_eq!(host_os(), HostOs::Other);
}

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
