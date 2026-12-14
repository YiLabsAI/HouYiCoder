//! Worktree-related composition helpers, split from composition.rs so that
//! file stays under the file-size gate. Holds the worktree controller wiring
//! (build + register the enter/exit tools) + the canonical git-root slug
//! derivation (shared across linked worktrees so the auto-scope memory dir is
//! the same regardless of which worktree is active).

use std::fs::read_to_string;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dunce::canonicalize;
use houyicoder_api::sandbox::SandboxSession;
use houyicoder_api::session::SessionLog;
use houyicoder_context::SessionId;
use houyicoder_core::agent::{
    EnterWorktreeTool, ExitWorktreeTool, ToolRegistry, WorktreeController,
};
use houyicoder_permission::{GuardedTool, ModeGate};
#[cfg(test)]
use houyicoder_sandbox::PlatformSession;
use houyicoder_session::SessionStore;
#[cfg(test)]
use std::env::temp_dir;
#[cfg(test)]
use std::fs::copy;
#[cfg(test)]
use std::fs::create_dir_all;
#[cfg(test)]
use std::fs::read_dir;
#[cfg(test)]
use std::fs::remove_dir_all;
use std::process::Command;
#[cfg(test)]
use std::process::Stdio;
#[cfg(test)]
use std::process::id;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

/// Build the worktree controller when both a workspace + a sandbox session
/// resolved, and register the enter/exit tools through the permission gate.
/// None when no sandbox session resolved (no isolation -> no worktree tools).
/// The controller's cwd handle starts as a dummy; the composition root calls
/// set_cwd_handle on it once the runner is built so enter/exit writes reach
/// the runner's ContextBuilder.
pub fn attach_worktree_controller(
    workspace: Option<&Path>,
    sandbox_session: Option<&Arc<dyn SandboxSession>>,
    store: &Arc<SessionStore>,
    session: SessionId,
    tools: &mut ToolRegistry,
    gate_dyn: &Arc<dyn ModeGate>,
) -> Option<Arc<WorktreeController>> {
    let (ws, sb) = (workspace?, sandbox_session?);
    let store_for_controller: Arc<dyn SessionLog> = store.clone();
    let controller = Arc::new(WorktreeController::new(
        ws.to_path_buf(),
        git_common_dir(ws).unwrap_or_else(|| ws.join(".git")),
        Arc::clone(sb),
        store_for_controller,
        session,
    ));
    tools.register(Arc::new(GuardedTool::new(
        Arc::new(EnterWorktreeTool::new(controller.clone())),
        gate_dyn.clone(),
    )));
    tools.register(Arc::new(GuardedTool::new(
        Arc::new(ExitWorktreeTool::new(controller.clone())),
        gate_dyn.clone(),
    )));
    Some(controller)
}

/// The canonical .git common dir for a workspace, canonicalized to the plain
/// Windows form (no verbatim prefix) so it is comparable with dunce-form
/// workspace roots. For a linked worktree this resolves the .git gitfile
/// indirection to the main repo's shared .git dir (where config, objects,
/// refs live); for a main repo it is the repo's own .git.
///
/// The directory layout answers first, so a checkout costs no process; the
/// git probe is the fallback for layouts this method cannot resolve (a
/// GIT_DIR-style checkout, a bare repository). None when neither resolves.
///
/// This is the path the worktree controller allow-backs into the narrow
/// fence so a linked worktree can read the main repo's .git/config and the
/// worktrees metadata dir. Passing the raw workspace .git here instead
/// would, for a linked worktree, hand the fence the gitfile (a text
/// pointer) rather than the common dir, so the allow-back would target a
/// non-existent path and git log would fail.
pub fn git_common_dir(ws: &Path) -> Option<PathBuf> {
    git_common_dir_from_layout(ws).or_else(|| git_common_dir_from_command(ws))
}

/// The shared git directory read straight from the workspace's .git entry. A
/// checkout keeps a .git directory; a linked worktree keeps a .git file
/// naming a per-worktree directory whose commondir file points at the shared
/// one. No process is started, so a caller that runs at session startup can
/// use the answer without paying for a spawn. A linked worktree whose
/// commondir file cannot be read answers None rather than mistaking the
/// per-worktree metadata directory for the shared one.
pub(super) fn git_common_dir_from_layout(ws: &Path) -> Option<PathBuf> {
    let dot_git = ws.join(".git");
    let (git_dir, is_gitfile) = if dot_git.is_dir() {
        (dot_git, false)
    } else {
        let body = read_to_string(&dot_git).ok()?;
        let target = body.trim().strip_prefix("gitdir:")?.trim();
        if target.is_empty() {
            return None;
        }
        (ws.join(target), true)
    };
    let common = match read_to_string(git_dir.join("commondir")) {
        Ok(body) => git_dir.join(body.trim()),
        Err(_) => {
            // A gitfile without a readable commondir points at the
            // per-worktree metadata directory, which is not the shared one.
            if is_gitfile {
                return None;
            }
            git_dir
        }
    };
    dunce::canonicalize(&common).ok()
}

#[expect(clippy::disallowed_methods, reason = "infra spawn, not model-driven")]
fn git_common_dir_from_command(ws: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(ws)
        .arg("rev-parse")
        .arg("--git-common-dir")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        return None;
    }
    // dunce on both branches: callers compare this path against workspace
    // roots that carry no Windows verbatim prefix, and a std canonicalize
    // form would never prefix-match them.
    dunce::canonicalize(ws.join(&s))
        .or_else(|_| dunce::canonicalize(Path::new(&s)))
        .ok()
}

/// The canonical git-root slug for a workspace, shared across linked
/// worktrees so the auto-scope memory dir is the same regardless of which
/// worktree is active. Falls back to the workspace's own dir name when git
/// is unavailable. Host-side git probing (not a sandboxed tool run), so the
/// spawn-chokepoint rule is allowed here.
pub fn git_canonical_slug(ws: &Path) -> String {
    let root = git_common_root(ws)
        .unwrap_or_else(|| dunce::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf()));
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| canonical_dir_name(ws));
    format!("{name}-{:08x}", stable_hash(&root.to_string_lossy()))
}

/// The main worktree root for a workspace, so a project-scope record is the
/// same from any linked worktree. None when git is unavailable.
pub fn git_common_root(ws: &Path) -> Option<PathBuf> {
    git_common_dir(ws).and_then(|dir| dir.parent().map(Path::to_path_buf))
}

/// A stable 32-bit hash of a path, used only to keep two repositories that
/// share a directory name apart. FNV-1a needs no dependency and answers the
/// same on every platform and toolchain.
fn stable_hash(s: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in s.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn canonical_dir_name(p: &Path) -> String {
    canonicalize(p)
        .ok()
        .and_then(|c| c.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "default".to_string())
}

#[cfg(test)]
mod tests;
