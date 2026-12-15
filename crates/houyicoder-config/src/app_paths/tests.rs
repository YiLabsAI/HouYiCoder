//! Tests for AppPaths resolution and sub-path accessors.

use std::path::Path;

use houyicoder_protocol::config_dir::config_dir_under;

use super::{AppPaths, PathEnv};

/// The config-home env value wins over the user home and names the root.
#[test]
fn test_config_home_overrides_home() {
    let env = PathEnv {
        config_home: Some("/tmp/apppaths-root-a".into()),
        home: Some("/tmp/real-home".into()),
        ..PathEnv::default()
    };
    let paths = AppPaths::resolve_with(env).expect("the override resolves a root");
    assert_eq!(paths.root(), Path::new("/tmp/apppaths-root-a"));
}

/// Without a config-home override the root is the dot directory under the
/// user home, and the user home is carried for callers that need it.
#[test]
fn test_root_derives_from_home() {
    let env = PathEnv {
        home: Some("/tmp/apppaths-home".into()),
        ..PathEnv::default()
    };
    let paths = AppPaths::resolve_with(env).expect("a home resolves a root");
    assert_eq!(
        paths.root(),
        config_dir_under(Path::new("/tmp/apppaths-home"))
    );
    assert_eq!(paths.user_home(), Some(Path::new("/tmp/apppaths-home")));
}

/// No config home and no user home is a typed error, not a guessed path.
#[test]
fn test_missing_home_is_error() {
    let paths = AppPaths::resolve_with(PathEnv::default());
    assert!(paths.is_err());
}

/// Every sub-path is relative to the root the object was built from.
#[test]
fn test_sub_paths_under_root() {
    let paths = AppPaths::from_root("/tmp/apppaths-root-b".into());
    assert_eq!(
        paths.settings(),
        Path::new("/tmp/apppaths-root-b/settings.json")
    );
    assert_eq!(
        paths.permissions(),
        Path::new("/tmp/apppaths-root-b/permissions.json")
    );
    assert_eq!(
        paths.skill_grants(),
        Path::new("/tmp/apppaths-root-b/skill-grants.json")
    );
    assert_eq!(paths.logs(), Path::new("/tmp/apppaths-root-b/logs"));
    assert_eq!(paths.cache(), Path::new("/tmp/apppaths-root-b/cache"));
    assert_eq!(paths.memory(), Path::new("/tmp/apppaths-root-b/memory"));
    assert_eq!(paths.projects(), Path::new("/tmp/apppaths-root-b/projects"));
    assert_eq!(
        paths.snapshots(),
        Path::new("/tmp/apppaths-root-b/snapshots")
    );
    assert_eq!(paths.skills(), Path::new("/tmp/apppaths-root-b/skills"));
    assert_eq!(paths.agents(), Path::new("/tmp/apppaths-root-b/agents"));
    assert_eq!(paths.plugins(), Path::new("/tmp/apppaths-root-b/plugins"));
    assert_eq!(
        paths.shell_snapshots(),
        Path::new("/tmp/apppaths-root-b/shell-snapshots")
    );
    assert_eq!(
        paths.history(),
        Path::new("/tmp/apppaths-root-b/history.jsonl")
    );
}

/// The sessions override points away from the root, and without it the
/// sessions directory sits under the root.
#[test]
fn test_sessions_override_and_default() {
    let env = PathEnv {
        home: Some("/tmp/apppaths-home".into()),
        sessions_dir: Some("/tmp/apppaths-sessions".into()),
        ..PathEnv::default()
    };
    let paths = AppPaths::resolve_with(env).expect("a root resolves");
    assert_eq!(paths.sessions(), Path::new("/tmp/apppaths-sessions"));
    let paths_default = AppPaths::from_root("/tmp/apppaths-root-c".into());
    assert_eq!(
        paths_default.sessions(),
        Path::new("/tmp/apppaths-root-c/sessions")
    );
}

/// The runtime override wins, then XDG, then the root run directory.
#[test]
fn test_runtime_resolution_order() {
    let no_override = AppPaths::from_root("/tmp/apppaths-root-d".into());
    assert_eq!(no_override.runtime(), Path::new("/tmp/apppaths-root-d/run"));
    let with_xdg = AppPaths::resolve_with(PathEnv {
        home: Some("/tmp/apppaths-home".into()),
        xdg_runtime_dir: Some("/tmp/xdg-run".into()),
        ..PathEnv::default()
    })
    .expect("a root resolves");
    assert_eq!(with_xdg.runtime(), Path::new("/tmp/xdg-run/houyicoder"));
    let with_explicit = AppPaths::resolve_with(PathEnv {
        home: Some("/tmp/apppaths-home".into()),
        runtime_dir: Some("/tmp/explicit-run".into()),
        xdg_runtime_dir: Some("/tmp/xdg-run".into()),
        ..PathEnv::default()
    })
    .expect("a root resolves");
    assert_eq!(with_explicit.runtime(), Path::new("/tmp/explicit-run"));
}
