//! Tests for the authority root composition and control membership.

use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::process::id;

use super::{AuthorityRoots, same_or_below};

/// A throwaway base directory, removed when the guard drops.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let root = temp_dir().join(format!("houyi-authority-{}-{tag}", id()));
        create_dir_all(&root).expect("scratch");
        Self(dunce::canonicalize(&root).expect("canonical scratch"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        remove_dir_all(&self.0).ok();
    }
}

fn roots(workspace: &Path, home: &Path, config_home: Option<&Path>) -> AuthorityRoots {
    AuthorityRoots::for_session(workspace, &[], Some(home), config_home)
}

#[test]
fn test_workspace_store_is_control() {
    let ws = Scratch::new("ws-store");
    let home = Scratch::new("home-store");
    let roots = roots(ws.path(), home.path(), None);
    create_dir_all(ws.path().join(".houyicoder")).expect("control dir");
    assert!(roots.is_control_path(&ws.path().join(".houyicoder/permissions.json")));
    assert!(roots.is_permission_store(&ws.path().join(".houyicoder/permissions.json")));
    assert!(roots.is_settings_store(&ws.path().join(".houyicoder/settings.local.json")));
    assert!(roots.is_skill_or_snapshot_dir(&ws.path().join(".houyicoder/skills")));
}

#[test]
fn test_foreign_fixture_is_data() {
    let ws = Scratch::new("ws-fixture");
    let home = Scratch::new("home-fixture");
    let fixture = Scratch::new("fixture-proj");
    let roots = roots(ws.path(), home.path(), None);
    let store = fixture.path().join(".houyicoder/permissions.json");
    assert!(!roots.is_control_path(&store), "a foreign fixture is data");
    assert!(!roots.is_permission_store(&store));
}

#[test]
fn test_custom_home_is_authority() {
    let ws = Scratch::new("ws-custom");
    let home = Scratch::new("home-custom");
    let config = Scratch::new("config-custom");
    let roots = roots(ws.path(), home.path(), Some(config.path()));
    assert!(roots.is_permission_store(&config.path().join("permissions.json")));
    assert!(roots.is_settings_store(&config.path().join("settings.json")));
    assert!(
        roots
            .snapshot_store_paths()
            .contains(&config.path().join("snapshots"))
    );
    // The shipped home store stays a root beside the relocated home: a
    // store written there still steers a later process that starts without
    // the relocation.
    assert!(roots.is_control_path(&home.path().join(".houyicoder/permissions.json")));
}

#[test]
fn test_home_tools_are_authority() {
    let ws = Scratch::new("ws-home");
    let home = Scratch::new("home-home");
    let roots = roots(ws.path(), home.path(), None);
    assert!(roots.is_settings_store(&home.path().join(".claude/settings.json")));
    assert!(roots.is_skill_or_snapshot_dir(&home.path().join(".agents/skills")));
}

#[test]
fn test_snapshot_stores_skip_tools() {
    let ws = Scratch::new("ws-snapshot");
    let home = Scratch::new("home-snapshot");
    let roots = roots(ws.path(), home.path(), None);
    let stores = roots.snapshot_store_paths();
    assert!(stores.contains(&ws.path().join(".houyicoder/snapshots")));
    assert!(stores.contains(&home.path().join(".houyicoder/snapshots")));
    assert!(
        !stores
            .iter()
            .any(|store| store.starts_with(home.path().join(".claude"))),
        "a version-control tool directory has no snapshot store"
    );
}

#[test]
fn test_component_case_ignored() {
    assert!(same_or_below(
        Path::new("/users/alice/workspace/.houyicoder"),
        Path::new("/Users/alice/workspace"),
    ));
    assert!(!same_or_below(
        Path::new("/users/other/workspace/.houyicoder"),
        Path::new("/Users/alice/workspace"),
    ));
}

#[cfg(windows)]
#[test]
fn test_drive_case_ignored() {
    assert!(same_or_below(
        Path::new("c:/repo/.houyicoder"),
        Path::new("C:/repo"),
    ));
}

#[test]
fn test_ordinary_file_is_data() {
    let ws = Scratch::new("ws-ordinary");
    let home = Scratch::new("home-ordinary");
    let roots = roots(ws.path(), home.path(), None);
    assert!(!roots.is_control_path(&ws.path().join("src/main.rs")));
    assert!(!roots.is_control_path(&ws.path().join(".houyicoder/sessions/log.jsonl")));
}

#[cfg(unix)]
#[test]
fn test_symlink_to_authority() {
    let ws = Scratch::new("ws-link");
    let home = Scratch::new("home-link");
    let roots = roots(ws.path(), home.path(), None);
    create_dir_all(ws.path().join(".houyicoder")).expect("control dir");
    symlink(ws.path().join(".houyicoder"), ws.path().join("store-link")).expect("symlink");
    assert!(roots.is_permission_store(&ws.path().join("store-link/permissions.json")));
}
