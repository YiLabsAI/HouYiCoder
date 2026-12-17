//! Tests for this module.

use super::*;
use houyicoder_config::ENV_HOUYICODER_CONFIG_HOME;
use std::env::current_dir;
use std::env::var;
use std::fs;
use std::process::id;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("houyi-paths-{tag}-{}", id()));
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

/// The explicit argument beats the environment value, matching the CLI
/// --project precedence; an empty raw value is skipped rather than
/// treated as an override.
#[test]
fn test_override_precedence() {
    let dir = temp_dir("precedence");
    let canonical = dunce::canonicalize(&dir).expect("canonical");
    let dir_str = dir.to_str().expect("dir str");

    let from_arg = override_workspace(Some(dir_str), Some("/ignored")).expect("arg wins");
    assert_eq!(from_arg, canonical);
    let from_env = override_workspace(Some(""), Some(dir_str)).expect("env wins");
    assert_eq!(from_env, canonical, "an empty argument falls to the env");
    assert!(
        override_workspace(None, Some("")).is_none(),
        "no override means the manifest walk decides"
    );
    fs::remove_dir_all(&dir).ok();
}

/// An override pointing at a directory that does not exist yet is still
/// an override, returned unchanged instead of falling through to the
/// walk.
#[test]
fn test_override_missing_passthrough() {
    let root = temp_dir("missing");
    let raw = root.join("not-created-yet");
    let raw_str = raw.to_str().expect("raw str");
    let got = override_workspace(Some(raw_str), None).expect("passthrough");
    assert_eq!(got, raw);
    fs::remove_dir_all(&root).ok();
}

/// The resolver honors an explicit argument end to end, in the plain
/// canonical form every consumer compares against.
#[test]
fn test_resolve_explicit_project() {
    let dir = temp_dir("resolve");
    let canonical = dunce::canonicalize(&dir).expect("canonical");
    let got = resolve_project_workspace(Some(dir.to_string_lossy().into_owned()))
        .expect("explicit project");
    assert_eq!(got, canonical);
    fs::remove_dir_all(&dir).ok();
}

/// The fallback canonicalizes, so a non-project dir's sessions match
/// across symlinked paths.
#[test]
fn test_cwd_fallback_canonical() {
    let cwd = current_dir().expect("cwd");
    let expected = dunce::canonicalize(&cwd).expect("canonical cwd");
    assert_eq!(cwd_fallback().expect("fallback"), expected);
}

/// The snapshot store sits outside the workspace when the home directory shares
/// the workspace's volume, so the agent's own find and grep do not walk cloned
/// trees. A store inside the tree both slows those searches and returns hits
/// from files that are not the working tree.
/// The store leaves the workspace when the config home shares its volume, and
/// stays workspace-local when it does not (clonefile needs one volume). Both
/// branches are asserted from the decision the function makes, so the test
/// holds on a host whose temp root is a separate filesystem.
#[test]
fn test_snapshot_store_location() {
    let dir = temp_dir("snap-store");
    let root = snapshot_store_root(&dir);
    // The config home the store resolves under. An explicit override wins,
    // then the home default.
    let home_store = var(ENV_HOUYICODER_CONFIG_HOME)
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            var("HOME")
                .ok()
                .map(PathBuf::from)
                .map(|home| home.join(".houyicoder"))
        })
        .map(|config| config.join("snapshots"));
    match home_store.filter(|store| same_volume(&dir, store)) {
        Some(store) => {
            assert_eq!(
                root,
                store.join(workspace_slug(&dir)),
                "same filesystem: the store sits under the config home, keyed by slug"
            );
            assert!(!root.starts_with(&dir), "and outside the workspace");
        }
        None => assert_eq!(
            root,
            dir.join(".houyicoder").join("snapshots"),
            "different filesystem: the store stays beside the workspace"
        ),
    }
    drop(fs::remove_dir_all(&dir));
}

/// An explicit home places the store under that home's config directory
/// rather than the environment's, and still keys it by the workspace slug.
#[test]
fn test_snapshot_store_home_joins() {
    let workspace = temp_dir("home-ws");
    let home = temp_dir("home-explicit");
    let root = snapshot_store_root_with_home(&workspace, Some(&home));
    assert_eq!(
        root,
        home.join(".houyicoder")
            .join("snapshots")
            .join(workspace_slug(&workspace)),
        "the explicit home receives the config directory and the workspace slug"
    );
    fs::remove_dir_all(&workspace).ok();
    fs::remove_dir_all(&home).ok();
}

/// Two workspaces with the same directory name get different stores: the slug
/// carries a hash of the full path, not just the last component.
#[test]
fn test_store_slug_keys_path() {
    let first = workspace_slug(Path::new("/work/a/repo"));
    let second = workspace_slug(Path::new("/work/b/repo"));
    assert_ne!(first, second, "same name, different path, different slug");
    assert!(first.starts_with("repo-"), "slug keeps the name: {first}");
    assert!(
        first
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'),
        "slug must be a safe directory name: {first}"
    );
}

/// A workspace whose name carries separators or spaces still yields a safe
/// directory name.
#[test]
fn test_store_slug_replaces_unsafe() {
    let slug = workspace_slug(Path::new("/work/we ird:name"));
    assert!(
        slug.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'),
        "unsafe characters must be replaced: {slug}"
    );
}

/// A long workspace name is capped so the store directory stays inside a
/// filesystem's name limit, and an empty name still yields a usable slug.
#[test]
fn test_store_slug_bounds() {
    let long = "a".repeat(200);
    let slug = workspace_slug(&PathBuf::from(format!("/work/{long}")));
    assert!(slug.len() <= 48 + 17, "slug stays bounded: {}", slug.len());
    assert!(
        slug.starts_with(&"a".repeat(48)),
        "the cap keeps the leading name: {slug}"
    );
    let root = workspace_slug(Path::new("/"));
    assert!(
        root.starts_with("workspace-"),
        "a path with no file name still yields a slug: {root}"
    );
}

#[test]
fn test_walk_finds_workspace_root() {
    // The sandbox must pin to the repo root, not the launch subdir. Build a
    // temp repo: root/Cargo.toml ([workspace]) + root/crate/Cargo.toml, then
    // walk up from crate/ and assert it returns the workspace root.
    let root = temp_dir("walk");
    let crate_dir = root.join("crate");
    fs::create_dir_all(&crate_dir).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crate\"]\n",
    )
    .unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"crate\"\n",
    )
    .unwrap();
    let found = nearest_marked_root(&dunce::canonicalize(&crate_dir).unwrap(), None);
    assert_eq!(found, Some(dunce::canonicalize(&root).unwrap()));
    fs::remove_dir_all(&root).ok();
}

#[test]
fn test_walk_none_outside_repo() {
    // A parent chain with no marker yields None; the home filter is covered
    // by test_home_git_ignored.
    let d = temp_dir("none");
    fs::create_dir_all(&d).unwrap();
    let found = nearest_marked_root(&dunce::canonicalize(&d).unwrap(), None);
    assert_eq!(
        found, None,
        "walk from a no-manifest dir must return None, got {found:?}"
    );
    fs::remove_dir_all(&d).ok();
}

/// A Git repository (a .git directory) is detected as the workspace even with
/// no Cargo.toml, so a non-Rust project resolves to its repository root.
#[test]
fn test_walk_finds_git_root() {
    let root = temp_dir("git");
    let sub = root.join("a/b");
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    let found = nearest_marked_root(&dunce::canonicalize(&sub).unwrap(), None);
    assert_eq!(found, Some(dunce::canonicalize(&root).unwrap()));
    fs::remove_dir_all(&root).ok();
}

/// A linked worktree's .git file marks the worktree root.
#[test]
fn test_walk_finds_worktree_gitfile() {
    let root = temp_dir("gitfile");
    let sub = root.join("a");
    fs::create_dir_all(&sub).unwrap();
    fs::write(root.join(".git"), "gitdir: /elsewhere/.git/worktrees/x\n").unwrap();
    let found = nearest_marked_root(&dunce::canonicalize(&sub).unwrap(), None);
    assert_eq!(found, Some(dunce::canonicalize(&root).unwrap()));
    fs::remove_dir_all(&root).ok();
}

/// A directory with no repository or manifest marker is still the workspace:
/// a session started in a plain, uninitialized project dir confines itself to
/// that dir instead of an isolated tempdir.
#[test]
fn test_plain_dir_is_workspace() {
    let dir = temp_dir("plain");
    let home = temp_dir("plain-home");
    let canonical = dunce::canonicalize(&dir).unwrap();
    let found = workspace_containing(&dir, Some(&home));
    assert_eq!(found, Some(canonical));
    fs::remove_dir_all(&dir).ok();
    fs::remove_dir_all(&home).ok();
}

/// An unknown home cannot be told apart from the launch directory, so a
/// markerless launch stays with the isolated tempdir instead of widening the
/// sandbox to whatever tree the process was started in.
#[test]
fn test_unknown_home_refuses() {
    let dir = temp_dir("home-unknown");
    assert_eq!(workspace_containing(&dir, None), None);
    fs::remove_dir_all(&dir).ok();
}

/// A repository at the home directory does not capture a nearer project dir:
/// dotfiles tracked at home must not make a session started below it treat
/// the home directory as its workspace.
#[test]
fn test_home_git_ignored() {
    let home = temp_dir("home-repo");
    fs::create_dir_all(home.join(".git")).unwrap();
    let project = home.join("scratch/demo");
    fs::create_dir_all(&project).unwrap();
    let canonical = dunce::canonicalize(&project).unwrap();
    let found = workspace_containing(&project, Some(&home));
    assert_eq!(
        found,
        Some(canonical),
        "the launch dir stays the workspace, got {found:?}"
    );
    fs::remove_dir_all(&home).ok();
}

/// The predicate and the fallback both refuse the home directory and the
/// filesystem root as a workspace, while a project below home stays valid.
#[test]
fn test_home_and_root_refused() {
    assert!(is_home_or_root(Path::new("/"), None));
    let home = temp_dir("home-frontier");
    assert!(is_home_or_root(&home, Some(&home)));
    let project = home.join("project");
    assert!(!is_home_or_root(&project, Some(&home)));
    assert_eq!(workspace_containing(&home, Some(&home)), None);
    assert_eq!(workspace_containing(Path::new("/"), None), None);
    fs::remove_dir_all(&home).ok();
}
