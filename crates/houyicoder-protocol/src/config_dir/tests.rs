//! Tests for the configuration directory name resolution.

use std::path::Path;

use super::DEFAULT_CONFIG_DIR_NAME;
use super::config_dir_name;
use super::config_dir_under;
use super::resolve_dir_name;

#[test]
fn test_name_falls_back() {
    assert_eq!(resolve_dir_name(None), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some("")), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some("   ")), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some(".")), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some("..")), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some("hy-wt")), "hy-wt");
    assert_eq!(resolve_dir_name(Some("  hy-wt  ")), "hy-wt");
}

#[test]
fn test_slash_override_refused() {
    assert_eq!(resolve_dir_name(Some("/abs")), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some("a/b")), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some("a\\b")), DEFAULT_CONFIG_DIR_NAME);
    assert_eq!(resolve_dir_name(Some("../up")), DEFAULT_CONFIG_DIR_NAME);
}

#[test]
fn test_under_root() {
    let under = config_dir_under(Path::new("/ws"));
    assert_eq!(under.parent(), Some(Path::new("/ws")));
    assert_eq!(
        under.file_name().and_then(|name| name.to_str()),
        Some(config_dir_name().as_str())
    );
}
