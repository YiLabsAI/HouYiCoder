//! The containment layer: the sandbox session and permission gate a run is
//! fenced by, the port view the gate asks for path bounds through, and the
//! bridges that carry persistent directory grants and the git common dir into
//! the kernel fence.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::degrade_with_notice;
use super::paths::exclude_local_state;
use super::resolve_project_workspace;
use super::skill::managed_skills_root;
use super::worktree::git_common_dir;
use crate::acp::client::fs::{ClientFsBridge, ClientFsSession};
use crate::sandbox_policy::{SandboxWarnings, network_policy_from, shell_program_from};
use houyicoder_api::sandbox::{Containment, Coverage, FenceCapability, SandboxSession, SideEffect};
use houyicoder_permission::{DefaultModeGate, RuleStore, StoreError};
use houyicoder_resilience::resource_breaker::{ResourceBreaker, ResourceBreakerConfig};
use houyicoder_sandbox::PlatformSession;
use houyicoder_skill::discover::user_skill_roots;

/// The fences and the permission gate one session runs under.
pub(super) struct SessionFences {
    pub(super) workspace: Option<PathBuf>,
    pub(super) sandbox_session: Option<Arc<dyn SandboxSession>>,
    pub(super) breaker: Arc<ResourceBreaker>,
    pub(super) warnings: SandboxWarnings,
    pub(super) gate: Arc<DefaultModeGate>,
}

/// Build the session's fences and permission gate.
///
/// The fence is the single authority over containment; the gate delegates
/// out-of-workspace path checks to it via ContainmentAdapter.
pub(super) fn build_session_fences(
    project: Option<String>,
    rule_store: Option<Arc<dyn RuleStore>>,
    client_fs: Option<ClientFsBridge>,
) -> SessionFences {
    let mut gate_builder = DefaultModeGate::new().with_trusted_hosts();
    if let Some(rule_store) = &rule_store {
        gate_builder = gate_builder.with_store(rule_store.clone());
    }
    let (network, network_warnings) =
        network_policy_from(&houyicoder_config::load_sandbox_network());
    let breaker = Arc::new(ResourceBreaker::new(ResourceBreakerConfig::default()));
    let workspace = resolve_project_workspace(project);
    if let Some(ws) = &workspace
        && let Err(error) = exclude_local_state(ws)
    {
        tracing::warn!("could not add local state to the repository exclude file ({error})");
    }
    let (shell, shell_warnings) = shell_program_from(
        &houyicoder_config::load_sandbox_shell(),
        workspace.as_deref(),
    );
    let program = shell.program;
    let fence = |s: PlatformSession| {
        s.with_breaker(breaker.clone())
            .with_network(network.clone())
            .with_shell_program(program.clone())
    };
    let tempdir_session = || {
        degrade_with_notice(
            PlatformSession::new(),
            "sandbox unavailable: no isolated tempdir session could be created",
            "the agent starts with no filesystem or command tools.",
        )
        .map(&fence)
    };
    let sandbox = match &workspace {
        Some(ws) => degrade_with_notice(
            PlatformSession::new_in_cwd(ws),
            &format!("sandbox could not pin to workspace {ws:?}"),
            "falling back to an isolated tempdir -- the agent's bash will NOT see your repo.",
        )
        .map(&fence)
        .or_else(tempdir_session),
        None => {
            tracing::warn!(
                "the launch directory could not be used as a project workspace (it is the user home, a filesystem root, or its path cannot be resolved); sandboxing to an isolated tempdir -- the agent's bash will NOT see your files. run houyi from a project directory or pass --project <path>."
            );
            tempdir_session()
        }
    };
    let sandbox_session: Option<Arc<dyn SandboxSession>> = sandbox.map(|s| {
        let base: Arc<dyn SandboxSession> = Arc::new(s);
        match &client_fs {
            Some(bridge) => {
                Arc::new(ClientFsSession::new(base, bridge.clone())) as Arc<dyn SandboxSession>
            }
            None => base,
        }
    });
    if let (Some(session), Some(store)) = (&sandbox_session, &rule_store)
        && let Err(error) = restore_directory_grants(session.as_ref(), store.as_ref())
    {
        // The fence keeps its base roots, so the tool refuses those paths
        // until the file is repaired; the gate reports the same file in its
        // startup notice.
        tracing::warn!(
            "startup: persistent directory authorizations did not re-attach ({error}); the fence starts without them"
        );
    }
    if let (Some(session), Some(ws)) = (&sandbox_session, workspace.as_deref()) {
        attach_git_common_dir(session.as_ref(), ws);
    }
    if let Some(session) = &sandbox_session {
        attach_user_skill_roots(session.as_ref());
    }
    if let Some(ref session) = sandbox_session {
        gate_builder = gate_builder.with_containment(Arc::new(ContainmentAdapter(session.clone())));
    }
    let gate = Arc::new(gate_builder);
    if let Some(ref session) = sandbox_session {
        // The gate routes a command by the dialect the session runs, so a
        // session that starts PowerShell is not judged by the POSIX rules.
        gate.set_shell(session.shell());
    }
    SessionFences {
        workspace,
        sandbox_session,
        breaker,
        warnings: SandboxWarnings {
            network: network_warnings,
            shell: shell_warnings,
        },
        gate,
    }
}

/// Adapter that delegates Containment to a SandboxSession's
/// as_containment method. Works around the double-trait-object
/// problem: Arc<dyn SandboxSession> cannot be cast to
/// Arc<dyn Containment> even when the concrete type implements both.
pub(crate) struct ContainmentAdapter(pub Arc<dyn SandboxSession>);

impl Containment for ContainmentAdapter {
    fn coverage(&self) -> Coverage {
        self.0
            .as_containment()
            .map(|c| c.coverage())
            .unwrap_or(Coverage::Unfenced)
    }
    fn would_block(&self, effect: SideEffect) -> Option<String> {
        self.0.as_containment().and_then(|c| c.would_block(effect))
    }

    fn capability(&self) -> FenceCapability {
        self.0
            .as_containment()
            .map(|c| c.capability())
            .unwrap_or(FenceCapability::NONE)
    }

    fn capability_revision(&self) -> u64 {
        self.0
            .as_containment()
            .map(|c| c.capability_revision())
            .unwrap_or(0)
    }

    fn denies_control_writes(&self) -> bool {
        self.0
            .as_containment()
            .is_some_and(|c| c.denies_control_writes())
    }
    fn boundary_root(&self) -> Option<Arc<Path>> {
        // The adapter wraps a SandboxSession; workspace_root is on SandboxSession
        // (not Containment), so delegate to the session directly. coverage() used
        // as_containment() because coverage is a fence property the session may
        // not own; root is a session property. Return Some whenever the session
        // reports a root (the gate's path-bounds check uses it; None means the
        // gate degrades to "do not ask", letting confine_path enforce).
        Some(self.0.workspace_root())
    }
    fn boundary_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .0
            .working_dirs()
            .into_iter()
            .map(PathBuf::from)
            .collect();
        dirs.extend(fence_temp_dirs(self.0.as_ref()));
        dirs
    }

    fn boundary_write_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .0
            .writing_dirs()
            .into_iter()
            .map(PathBuf::from)
            .collect();
        dirs.extend(fence_temp_dirs(self.0.as_ref()));
        dirs
    }
}

/// The directories the fence already lets a tool touch besides the workspace.
///
/// The session scratch directory and whatever shared temp roots the backend
/// reports are writable through the fence, so a tool that reads or writes
/// there is inside it and the gate has nothing to ask about. Leaving them out
/// made a write to a temporary file look like an escape from the workspace,
/// which is how a model writing scratch output ended up facing a
/// directory-capability card.
///
/// Which shared roots qualify is the backend's answer, not a constant here.
/// A fence whose ruleset opens the system temp root leaves a write there
/// inside it; a path-based ruleset that grants only the workspace and the
/// scratch directory leaves the same write outside. Naming the roots in this
/// layer made the gate approve calls the second kind of fence then refuses.
fn fence_temp_dirs(session: &dyn SandboxSession) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(scratch) = session.scratch_dir() {
        dirs.push(scratch);
    }
    for path in session.shared_temp_roots() {
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Restore persistent directory grants from the rule store into the kernel
/// fence. Directories the user persisted (via /permissions AddDir or an
/// approval card) live in the store's envelope; the fence is in-memory and
/// starts empty, so without this bridge a persistent directory auth is silent
/// on restart — the store has it, but the kernel fence does not, and the tool
/// still refuses.
///
/// A stored entry re-attaches only while the path still resolves to the
/// directory it was saved for. The saved spelling is already resolved, so a
/// path that resolves elsewhere now — the directory is gone, or the same name
/// leads through a different link — names a directory the user never
/// approved, and attaching it would hand over whatever it points at today.
/// Skipping is also why a deleted directory cannot brick startup.
///
/// A store that cannot be read fails the restore rather than returning no
/// grants: the fence keeps its base roots either way, but the caller has to
/// report the file the user needs to repair instead of presenting the fence
/// without those grants as the whole list.
pub(crate) fn restore_directory_grants(
    session: &dyn SandboxSession,
    store: &dyn RuleStore,
) -> Result<(), StoreError> {
    let write_dirs = store.try_load_directories()?;
    let read_dirs = store.try_load_read_directories()?;
    let mut stale = 0;
    let mut refused = 0;
    for dir in &write_dirs {
        if !still_names_granted_dir(dir) {
            stale += 1;
        } else if session.add_working_dir(&dir.to_string_lossy()).is_err() {
            refused += 1;
        }
    }
    for dir in &read_dirs {
        if !still_names_granted_dir(dir) {
            stale += 1;
        } else if session.add_reading_dir(&dir.to_string_lossy()).is_err() {
            refused += 1;
        }
    }
    let total = write_dirs.len() + read_dirs.len();
    if stale + refused > 0 {
        tracing::warn!(
            "startup: {} of {total} persistent directory authorizations did not re-attach ({stale} no longer resolve to the directory they were granted for, {refused} the fence refused); the corresponding tools will refuse those paths",
            stale + refused
        );
    }
    Ok(())
}

/// Whether a stored directory grant still resolves to itself. Both sides of
/// the comparison are resolved the same way, so a Windows path keeps the
/// plain form this crate stores rather than the verbatim form the platform
/// returns.
fn still_names_granted_dir(stored: &Path) -> bool {
    dunce::canonicalize(stored).is_ok_and(|now| now == stored)
}

/// Allow-back the repo git common dir when the workspace is a linked
/// worktree, so git can write there.
///
/// A linked worktree holds a .git FILE pointing at the main repo's shared
/// .git dir, and that is where git actually writes: the index lives at
/// <common>/worktrees/<name>/index, and every commit writes objects and refs
/// under <common>. The fence's write allow-back covers the workspace, and for
/// a linked worktree the common dir sits OUTSIDE it, so without this bridge
/// every git write fails -- add, commit, and stash all abort with
/// "Unable to create <common>/worktrees/<name>/index.lock: Operation not
/// permitted". The enter-worktree path already allow-backs the common dir
/// when it narrows the fence; a session that simply STARTS with its cwd
/// inside an existing worktree never went through that path, so it was left
/// unable to commit.
///
/// A main repo needs nothing: its common dir is <workspace>/.git, already
/// inside the workspace allow-back, so the call is skipped. The write denies
/// that matter survive either way -- hooks and config stay write-denied by
/// the mandatory deny segment, which lands after every allow-back.
pub(crate) fn attach_git_common_dir(session: &dyn SandboxSession, workspace: &Path) {
    // Normalize before anything consumes the path, not just before the
    // comparison: the git probe and the containment check must see the same
    // plain form. Production workspaces arrive from the resolver in dunce
    // form, but a std-canonicalized caller would on Windows carry the
    // verbatim prefix, which never prefix-matches the plain-form common dir;
    // git for Windows is also widely reported to reject it, which would fail
    // the probe and leave the allow-back a silent no-op.
    let ws = dunce::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let Some(common) = git_common_dir(&ws) else {
        return;
    };
    if common.starts_with(&ws) {
        return;
    }
    if let Err(e) = session.add_working_dir(&common.to_string_lossy()) {
        tracing::warn!(
            "startup: could not allow-back the git common dir {}: {e}; git writes from this worktree will be refused by the fence",
            common.display()
        );
    }
    if let Some(repo_root) = common.parent()
        && let Err(e) = session.add_reading_dir(&repo_root.to_string_lossy())
    {
        tracing::warn!(
            "startup: could not allow-back read access to the main checkout {}: {e}",
            repo_root.display()
        );
    }
}

// Every backend admits runtime grants now: macOS re-renders the seatbelt
// profile at the next spawn, Linux hands the grant set to the fence helper
// in argv, and Windows widens the resolver (its job object carries no path
// primitive, so the grant never claims kernel backing). The restore and
// allow-back flows tested here therefore run on every platform, and path
// comparisons go through dunce on both sides.

#[cfg(test)]
mod tests;

/// Grant the user's own skill trees read-only.
///
/// A skill discovered from the user's tree is loaded by reading it, and the
/// read tool goes through the same fence as any other file. Without this the
/// fence refuses the path and the agent is told a skill it was offered cannot
/// be read. Only trees that exist are granted, so a machine that never had one
/// pays nothing.
fn attach_user_skill_roots(session: &dyn SandboxSession) {
    let mut roots = houyicoder_config::user_home_dir()
        .map(|home| user_skill_roots(&home))
        .unwrap_or_default();
    // The managed tree is a system path, so it does not depend on a home
    // resolving: discovery reads it either way.
    roots.push(managed_skills_root());
    grant_read_roots(session, &roots);
}

/// The same grant for a named home, so the caller that resolves the real home
/// and the test that proves the grant stay separate.
#[cfg(test)]
fn attach_user_skill_roots_in(session: &dyn SandboxSession, home: &Path) {
    grant_read_roots(session, &user_skill_roots(home));
}

/// Grant every root that exists, reporting one the fence refuses.
fn grant_read_roots(session: &dyn SandboxSession, roots: &[PathBuf]) {
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        if session.add_reading_dir(&root.to_string_lossy()).is_err() {
            tracing::warn!(
                "startup: the fence refused read access to the skill tree at {}; skills discovered there will be refused when read",
                root.display()
            );
        }
    }
}
