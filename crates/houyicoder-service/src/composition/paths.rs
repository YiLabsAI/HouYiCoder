//! Workspace + session-log path resolution. Split from composition.rs to
//! keep that file under the file-size gate.
//!
//! Every canonicalization here goes through dunce, so the workspace leaves
//! this module in the plain form with no Windows verbatim prefix. Consumers
//! compare this path against dunce-form grant sets and hand it to git probes;
//! a std canonicalize form would never prefix-match the grants, and git for
//! Windows is widely reported to reject it as well.

use houyicoder_api::path::home_directory;
use houyicoder_config::AppPaths;
use houyicoder_platform::host::fs::same_volume;
use std::env::current_dir;
use std::env::var;
use std::fs::read_to_string;
use std::path::{Path, PathBuf};

/// The workspace override decision: the first non-empty raw value wins and is
/// normalized to the plain canonical form; None means no override, so the
/// caller falls through to the manifest walk. An override pointing at a
/// directory that does not exist yet passes through unchanged -- it is still
/// an override. Split out of the resolver so precedence and normalization
/// are testable without touching the process environment.
fn override_workspace(project: Option<&str>, env_value: Option<&str>) -> Option<PathBuf> {
    for raw in [project, env_value].into_iter().flatten() {
        if !raw.is_empty() {
            let pb = PathBuf::from(raw);
            return Some(dunce::canonicalize(&pb).unwrap_or(pb));
        }
    }
    None
}

/// Resolve the workspace root the sandbox should pin to, so the agent's bash
/// lands in the repo (and can see + edit the code it is developing), never in
/// the inherited home dir. Order: an explicit project override (set by the
/// CLI --project flag), then HOUYICODER_PROJECT, then walk up from the
/// current dir for a repository or Cargo manifest, then the current dir
/// itself. Returns None when the current dir cannot be resolved (for example,
/// it was deleted), when the user home is unknown and no marker was found, or
/// when the dir is the user home or a filesystem root — the caller degrades to
/// a tempdir session with a notice. The environment read is a thin shell
/// around the pure decision in workspace_containing, where the testable logic
/// lives.
pub fn resolve_project_workspace(project: Option<String>) -> Option<PathBuf> {
    const ENV_PROJECT: &str = houyicoder_config::ENV_HOUYICODER_PROJECT;
    if let Some(ws) = override_workspace(project.as_deref(), var(ENV_PROJECT).ok().as_deref()) {
        return Some(ws);
    }
    let start = current_dir().ok()?;
    workspace_containing(&start, home_directory().as_deref())
}

/// The workspace a session started at start belongs to: the nearest marked
/// ancestor, else start itself unless it is the user home or a filesystem
/// root, which a session must not widen to.
fn workspace_containing(start: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let start = dunce::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    if let Some(marked) = nearest_marked_root(&start, home) {
        return Some(marked);
    }
    // An unknown home cannot be told apart from the launch directory, and
    // accepting it would widen the sandbox to a whole home tree. Stay with
    // the isolated tempdir, which is what a markerless launch did before.
    let home = Some(home?);
    (!is_home_or_root(&start, home)).then_some(start)
}

/// Walk up from a canonical start; return the nearest directory that marks a
/// workspace, skipping the user home and the filesystem root.
///
/// A Git repository (a .git directory or a linked worktree .git file) is the
/// strongest marker, then a Cargo workspace manifest ([workspace] in
/// Cargo.toml), then any Cargo.toml, then None. The home and root are
/// skipped per candidate, so a nearer project still resolves when an outer
/// ancestor is the user home.
fn nearest_marked_root(start: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let mut git_root: Option<PathBuf> = None;
    let mut workspace_root: Option<PathBuf> = None;
    let mut any_root: Option<PathBuf> = None;
    let mut dir: Option<PathBuf> = Some(start.to_path_buf());
    while let Some(d) = dir {
        let git = d.join(".git");
        if git_root.is_none() && (git.is_dir() || git.is_file()) {
            git_root = Some(d.clone());
        }
        let manifest = d.join("Cargo.toml");
        if manifest.is_file() {
            any_root = Some(d.clone());
            if workspace_root.is_none()
                && read_to_string(&manifest)
                    .map(|body| body.contains("[workspace]"))
                    .unwrap_or(false)
            {
                workspace_root = Some(d.clone());
            }
        }
        dir = d.parent().map(PathBuf::from);
    }
    [git_root, workspace_root, any_root]
        .into_iter()
        .flatten()
        .find(|candidate| !is_home_or_root(candidate, home))
}

/// Whether a path is the user home or the filesystem root, which a session
/// must not treat as a project root.
fn is_home_or_root(path: &Path, home: Option<&Path>) -> bool {
    if path.parent().is_none() {
        return true;
    }
    let Some(home) = home else {
        return false;
    };
    let path = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home = dunce::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    path == home
}

/// The fallback for a launch dir that resolved to no workspace because it is
/// the user home or a filesystem root: the canonicalized current dir, so a
/// session's recorded cwd matches across symlinked paths (macOS /tmp vs
/// /private/tmp). A cwd that cannot be resolved has no directory to
/// canonicalize and yields None here.
fn cwd_fallback() -> Option<PathBuf> {
    current_dir()
        .ok()
        .and_then(|p| dunce::canonicalize(&p).ok().or(Some(p)))
}

/// The canonical workspace path a session's descriptor cwd should record + the
/// value --continue converges on. resolve_project_workspace when it resolves
/// a workspace, else the canonicalized current dir for the home and root
/// cases. A cwd that cannot be resolved yields an empty value.
pub fn workspace_cwd(project: Option<String>) -> String {
    resolve_project_workspace(project)
        .or_else(cwd_fallback)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Where the workspace's snapshot store lives. It is kept outside the
/// workspace tree so the agent's own find and grep do not walk cloned copies of
/// the repository, which both slows the search down and returns hits from
/// files that are not the working tree.
///
/// clonefile and FICLONE only work within one volume, so the store stays
/// workspace-local when the home directory is on a different volume: a cross
/// volume store would silently turn every snapshot into a full copy, which is
/// slower and larger than the alternative it was meant to improve.
#[cfg(test)]
pub fn snapshot_store_root(workspace: &Path) -> PathBuf {
    snapshot_store_root_with_home(workspace, None)
}

/// The same resolution with the home a test handed the assembly: its root
/// lands inside that directory instead of the environment's, so a test
/// process never sees (or relinks against) the machine's real snapshots.
pub fn snapshot_store_root_with_home(workspace: &Path, home: Option<&Path>) -> PathBuf {
    let home_store = home
        .map(|h| h.join(".houyicoder"))
        .or_else(|| {
            var(houyicoder_config::ENV_HOUYICODER_CONFIG_HOME)
                .ok()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| home_directory().map(|home| home.join(".houyicoder")))
        .map(|cfg| cfg.join("snapshots"))
        .filter(|dir| same_volume(workspace, dir));
    match home_store {
        Some(dir) => dir.join(workspace_slug(workspace)),
        None => workspace.join(".houyicoder").join("snapshots"),
    }
}

/// A filesystem-safe, stable directory name for one workspace: its own name
/// plus a hash of the full path, so two checkouts named alike do not share a
/// store.
///
/// The hash is taken over the path as given, so callers pass the canonical
/// form: the same workspace spelled through a symlink would otherwise mint a
/// second store, and the second store's migration would find the first one's
/// snapshots already there.
fn workspace_slug(workspace: &Path) -> String {
    let raw_name = workspace
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let name: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    let mut hash: u64 = 5381;
    for byte in workspace.to_string_lossy().as_bytes() {
        hash = hash.wrapping_mul(33) ^ u64::from(*byte);
    }
    format!("{name}-{hash:016x}")
}

/// The sessions root. Each session lives in <sid>/log.jsonl under this.
/// sid-keyed (NOT cwd-slug) so a session survives its original dir being
/// deleted -- resume the log from anywhere. session.json records the
/// original cwd for the listing and the cross-workspace warning; the
/// runtime workspace follows the current launch directory or --project.
/// Default: the sessions directory under the config home. A sessions-dir env
/// override points at a custom root (used by the PTY test harness to land each
/// test's session log in an isolated temp dir, never the developer real home).
/// Public so the CLI resume path builds a file backend at the same root.
pub fn session_log_root() -> PathBuf {
    match AppPaths::resolve() {
        Ok(paths) => paths.sessions(),
        // No home and no override: keep the legacy env-only fallback so a
        // caller that cannot resolve a root still has a deterministic path.
        Err(_) => match var(houyicoder_config::ENV_HOUYICODER_SESSIONS_DIR) {
            Ok(p) if !p.is_empty() => PathBuf::from(p),
            _ => home_directory()
                .unwrap_or_default()
                .join(".houyicoder")
                .join("sessions"),
        },
    }
}

mod workspace_exclude;

pub use workspace_exclude::exclude_local_state;

#[cfg(test)]
mod tests;
