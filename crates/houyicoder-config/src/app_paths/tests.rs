//! Tests for AppPaths resolution and sub-path accessors.

use std::env::temp_dir;
use std::path::PathBuf;

use houyicoder_protocol::config_dir::config_dir_under;

use super::{AppPaths, AppPathsError, PathEnv};

/// The config-home env value wins over the user home and names the root.
#[test]
fn test_config_home_overrides_home() {
    let root = temp_dir().join("apppaths-root-a");
    let env = PathEnv {
        config_home: Some(root.clone()),
        home: Some(temp_dir().join("real-home")),
        ..PathEnv::default()
    };
    let paths = AppPaths::resolve_with(env).expect("the override resolves a root");
    assert_eq!(paths.root(), root.as_path());
}

/// Without a config-home override the root is the dot directory under the
/// user home, and the user home is carried for callers that need it.
#[test]
fn test_root_derives_from_home() {
    let home = temp_dir().join("apppaths-home");
    let env = PathEnv {
        home: Some(home.clone()),
        ..PathEnv::default()
    };
    let paths = AppPaths::resolve_with(env).expect("a home resolves a root");
    assert_eq!(paths.root(), config_dir_under(&home));
    assert_eq!(paths.user_home(), Some(home.as_path()));
}

/// No config home and no user home is a typed error, not a guessed path.
#[test]
fn test_missing_home_is_error() {
    let paths = AppPaths::resolve_with(PathEnv::default());
    assert!(paths.is_err());
}

/// A relative config-home override is refused: it would place authority files
/// under the process cwd, which the model can write.
#[test]
fn test_relative_config_home_rejected() {
    let env = PathEnv {
        config_home: Some(PathBuf::from("relative-config")),
        ..PathEnv::default()
    };
    assert_eq!(AppPaths::resolve_with(env), Err(AppPathsError));
}

/// Every sub-path is relative to the root the object was built from.
#[test]
fn test_sub_paths_under_root() {
    let root = temp_dir().join("apppaths-root-b");
    let paths = AppPaths::from_root(root.clone());
    assert_eq!(paths.settings(), root.join("settings.json"));
    assert_eq!(paths.permissions(), root.join("permissions.json"));
    assert_eq!(paths.skill_grants(), root.join("skill-grants.json"));
    assert_eq!(paths.logs(), root.join("logs"));
    assert_eq!(paths.cache(), root.join("cache"));
    assert_eq!(paths.memory(), root.join("memory"));
    assert_eq!(paths.projects(), root.join("projects"));
    assert_eq!(paths.snapshots(), root.join("snapshots"));
    assert_eq!(paths.skills(), root.join("skills"));
    assert_eq!(paths.agents(), root.join("agents"));
    assert_eq!(paths.plugins(), root.join("plugins"));
    assert_eq!(paths.shell_snapshots(), root.join("shell-snapshots"));
    assert_eq!(paths.history(), root.join("history.jsonl"));
}

/// The sessions override points away from the root, and without it the
/// sessions directory sits under the root.
#[test]
fn test_sessions_override_and_default() {
    let sessions = temp_dir().join("apppaths-sessions");
    let env = PathEnv {
        home: Some(temp_dir().join("apppaths-home")),
        sessions_dir: Some(sessions.clone()),
        ..PathEnv::default()
    };
    let paths = AppPaths::resolve_with(env).expect("a root resolves");
    assert_eq!(paths.sessions(), sessions.as_path());
    let root = temp_dir().join("apppaths-root-c");
    let paths_default = AppPaths::from_root(root.clone());
    assert_eq!(paths_default.sessions(), root.join("sessions"));
}

/// The runtime override wins, then XDG, then the root run directory.
#[test]
fn test_runtime_resolution_order() {
    let root = temp_dir().join("apppaths-root-d");
    let no_override = AppPaths::from_root(root.clone());
    assert_eq!(no_override.runtime(), root.join("run"));
    let xdg = temp_dir().join("xdg-run");
    let with_xdg = AppPaths::resolve_with(PathEnv {
        home: Some(temp_dir().join("apppaths-home")),
        xdg_runtime_dir: Some(xdg.clone()),
        ..PathEnv::default()
    })
    .expect("a root resolves");
    assert_eq!(with_xdg.runtime(), xdg.join("houyicoder"));
    let explicit = temp_dir().join("explicit-run");
    let with_explicit = AppPaths::resolve_with(PathEnv {
        home: Some(temp_dir().join("apppaths-home")),
        runtime_dir: Some(explicit.clone()),
        xdg_runtime_dir: Some(xdg),
        ..PathEnv::default()
    })
    .expect("a root resolves");
    assert_eq!(with_explicit.runtime(), explicit.as_path());
}
