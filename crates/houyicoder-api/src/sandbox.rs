//! The sandbox execution port: the engine-facing contract for running
//! shell commands and file operations inside an OS-level fence. Signatures
//! reference context payload types (ExecConfig, ExecResult, DirEntry,
//! SandboxError). The concrete kernel-fenced backend (macOS Seatbelt today;
//! Linux bubblewrap/landlock/seccomp tracked follow-up) lives in the sandbox
//! crate; the engine depends on this trait so it does not depend on the
//! sandbox impl crate.
//!
//! Command interpretation is backend-defined: exec() takes a command string
//! whose shell and argv layout the backend selects (POSIX sh on Unix today).
//! A backend MUST NOT hard-wire a shell that is absent on the target platform
//! (no sh on bare Windows) — a future cross-platform backend picks its own
//! interpreter. The fence (process group + wall timeout + whole-tree group
//! kill, plus resource caps where the platform has a per-tree primitive) is
//! enforced per-call by the backend; a Tool overrides the per-call ExecConfig.

use crate::{capture::RawOutputReceiver, path::normalize_host_path, shell::Shell};
use houyicoder_async::PFut;
use houyicoder_context::{DirEntry, ExecConfig, ExecResult, SandboxError};
use houyicoder_platform::host::fs::write_no_follow;
use houyicoder_platform::host::text::{OutputEncoding, output_encoding_for_shell};
use houyicoder_protocol::frontend::status::SANDBOX_LABEL_OFF;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// How wide the network fence is opened for a session.
///
/// Deliberately binary. There is no port-scoped middle tier: allowing outbound
/// port 443 reads as a narrowing but contains nothing, because anything worth
/// exfiltrating data to accepts connections on 443, while the tier breaks
/// legitimate traffic on every other port. Real egress containment requires a
/// proxy that resolves hostnames, which is a separate stage of this work. Until
/// that exists the posture is either contained or open, stated plainly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Egress {
    /// No outbound reachability. The kernel refuses the connection.
    #[default]
    Denied,
    /// Any host, any port. Not a contained posture and not presented as one.
    Unrestricted,
}

/// Which unix domain socket paths local IPC may use.
///
/// A separate axis from egress, because a unix socket is local IPC rather than
/// network reachability, yet the kernel classes both under the same operation
/// family: denying the network operation class also denies unix sockets. An ssh
/// agent, a container daemon, or a build daemon therefore needs an explicit
/// allow-back even when egress stays denied.
///
/// Modelled as an enum rather than a boolean + list, so that "allow
/// everything" and "allow these paths" cannot both be set.
/// In a boolean-only model the boolean silently wins over a
/// non-empty list, which makes a contradictory config look
/// effective while being ignored.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UnixSockets {
    /// No unix socket use at all.
    #[default]
    Denied,
    /// Only these paths, each matched as a subpath.
    Paths(Vec<String>),
    /// Every path. Broad: includes sockets that themselves proxy to the
    /// network, so this can defeat a denied egress posture.
    All,
}

/// The network fence configuration for a session.
///
/// Every field's default is its narrowest value, so Default is full
/// containment and each opening is an explicit opt-in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct NetworkPolicy {
    /// Outbound reachability.
    pub egress: Egress,
    /// Local IPC over unix domain sockets.
    pub unix_sockets: UnixSockets,
    /// Allow bind and accept on loopback, for a dev server or test harness
    /// started inside the fence. Grants no egress.
    pub allow_local_binding: bool,
}

impl NetworkPolicy {
    /// The fully contained policy: no egress, no unix sockets, no local bind.
    /// Named so call sites read as a posture rather than as a struct literal.
    #[must_use]
    pub fn contained() -> Self {
        Self::default()
    }

    /// True when the policy permits outbound reachability to arbitrary hosts.
    /// Callers that describe the posture to a user (the permission prompt, the
    /// status line) branch on this rather than matching the enum, so a future
    /// proxy tier changes one place.
    #[must_use]
    pub fn allows_egress(&self) -> bool {
        matches!(self.egress, Egress::Unrestricted)
    }
}

/// A backend-supplied restore action: reverts the fence to its pre-narrow
/// state. Captured by the guard so the api crate stays backend-agnostic.
pub type FenceRestore = Box<dyn FnOnce() -> Result<(), String> + Send + Sync>;

/// A guard that restores the sandbox fence to its pre-narrow state. Returned
/// by SandboxSession::restrict_to_worktree; Drop runs the restore best-effort
/// (logs on failure, never panics — AGENTS.md no-panics). For an explicit
/// restore with a real error, call restore() before dropping.
///
/// The restore action is backend-specific (the concrete session knows how it
/// narrowed + how to revert), so it is captured as a closure the backend
/// supplies. The guard is a concrete struct so Drop runs (a trait object Drop
/// would not fire).
pub struct WorktreeFenceGuard {
    restore: Mutex<Option<FenceRestore>>,
}

impl WorktreeFenceGuard {
    pub fn new(restore: FenceRestore) -> Self {
        Self {
            restore: Mutex::new(Some(restore)),
        }
    }

    /// Explicit restore on the happy path (worktree exit). Returns the
    /// backend error so the caller can surface it. Idempotent: a second call
    /// is a no-op (the restore closure ran once).
    pub fn restore(&self) -> Result<(), SandboxError> {
        let f = self.restore.lock().ok().and_then(|mut g| g.take());
        match f {
            Some(fn_) => fn_().map_err(SandboxError::Io),
            None => Ok(()),
        }
    }
}

impl Drop for WorktreeFenceGuard {
    fn drop(&mut self) {
        // Best-effort restore on drop (worktree exit without explicit restore,
        // or a controller panic). Never panic — a poisoned lock or a failed
        // restore logs and lets the process continue.
        if let Ok(mut g) = self.restore.lock()
            && let Some(fn_) = g.take()
            && let Err(e) = fn_()
        {
            tracing::warn!("worktree fence best-effort restore failed: {e}");
        }
    }
}

/// The side-effect level a tool produces. Ordered by ascending risk. The gate
/// uses this to decide which validators to run and, via the Containment trait,
/// whether the fence would block the call before the decision is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SideEffect {
    /// Pure read, no observable mutation: read, view, ls, grep.
    None,
    /// Filesystem mutation: write, edit, multiedit.
    Filesystem,
    /// Network fetch: web fetch.
    Network,
    /// Shell execution: bash.
    Exec,
}

impl SideEffect {
    /// A short stable label for metrics buckets and audit records.
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Filesystem => "filesystem",
            Self::Network => "network",
            Self::Exec => "exec",
        }
    }
}

/// Whether a call is covered by the execution fence, and if so, which paths
/// the fence permits writes to. The gate constructs a FenceProof from this
/// (the proof token that allows an auto-allow under the containment contract);
/// the proof only needs the writable-root count, so this carries exactly that.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Coverage {
    /// The fence is active and covers the call; the writable roots are the
    /// paths inside the fence the agent may write. This variant also asserts
    /// that the kernel decides what the process may read: a backend that
    /// bounds writes without hiding reads, or the reverse, reports this
    /// coverage but must override the capability query rather than inherit
    /// the default.
    Fenced { writable_roots: Vec<PathBuf> },
    /// No fence is active (the session has no kernel sandbox).
    Unfenced,
}

/// One axis a fence can contain. The axes are separate because a backend
/// rarely contains all of them: a path-based fence bounds where a process
/// reads and writes while imposing no ruleset on its sockets. A caller that
/// lets the first stand for the second hands out a permission the kernel
/// never promised.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FenceAxis {
    /// Where the process may write.
    Writes,
    /// What the process may read.
    Reads,
    /// What the process may reach over the network.
    Network,
}

/// What a fence contains, axis by axis. A relaxed verdict may rest on an
/// axis only when that axis is contained; naming the axis at the call site
/// keeps the premise reviewable, and a missing axis keeps the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FenceCapability {
    /// Where the process may write.
    pub writes: bool,
    /// What the process may read.
    pub reads: bool,
    /// What the process may reach over the network.
    pub network: bool,
}

impl FenceCapability {
    /// No axis contained.
    pub const NONE: Self = Self {
        writes: false,
        reads: false,
        network: false,
    };

    /// The filesystem axes contained and the network axis open. This is what
    /// a path-only fence provides. The network axis stays open until a
    /// backend declares it, because assuming it would turn an untested
    /// promise into a remembered permission.
    pub const fn filesystem() -> Self {
        Self {
            writes: true,
            reads: true,
            network: false,
        }
    }

    /// Whether the fence contains this axis.
    pub const fn confines(self, axis: FenceAxis) -> bool {
        match axis {
            FenceAxis::Writes => self.writes,
            FenceAxis::Reads => self.reads,
            FenceAxis::Network => self.network,
        }
    }
}

/// The query interface a fence exposes to the permission gate BEFORE the gate
/// makes its decision. This is the contract that lets the gate know the fence
/// state without depending on the sandbox implementation crate: the gate holds
/// a Containment trait object and calls coverage() to build a proof +
/// would_block() to attach a note when the fence is expected to reject the
/// call even after consent.
///
/// A per-command boolean is the simpler shape; this enum is richer:
/// coverage() returns the writable roots (not just a flag), and
/// would_block() is a pre-decision query (a boolean-only model lacks
/// this — its fence blocks at execution time; the gate never sees it).
pub trait Containment: Send + Sync {
    /// What the fence covers right now. The gate builds a FenceProof from this
    /// when the side effect is Exec (the proof token's eligibility check).
    fn coverage(&self) -> Coverage;

    /// What the fence contains, axis by axis. The default follows the
    /// fenced-coverage contract: both filesystem axes are kernel decisions
    /// and the network axis stays open because a path fence imposes no
    /// ruleset on sockets. A backend that contains only one path axis, or
    /// that controls egress, reports its own axes here instead of inheriting
    /// an axis it does not enforce.
    fn capability(&self) -> FenceCapability {
        match self.coverage() {
            Coverage::Fenced { .. } => FenceCapability::filesystem(),
            Coverage::Unfenced => FenceCapability::NONE,
        }
    }

    /// A counter that advances when the effective capability changes: a
    /// directory grant is added or revoked, or the fence narrows to a
    /// worktree and is restored. A caller that installs a grant reads it
    /// before and after, so an install the fence did not apply is caught
    /// instead of reported as saved.
    fn capability_revision(&self) -> u64 {
        0
    }

    /// Whether the fence would reject this side effect, and a human-readable
    /// note explaining why. None when the fence permits the effect. The gate
    /// attaches this as containment_note on an Ask so the user knows the fence
    /// will block even if they approve -- information, not a rejection.
    fn would_block(&self, effect: SideEffect) -> Option<String>;

    /// The canonical workspace root the fence is bound to. None when the
    /// fence is not narrowed or is a stub — a gate-side path-bounds check then
    /// degrades to conservative (the gate does not guess in-bounds; the tool's
    /// confine_path is the backstop). Default None so a non-fence Containment
    /// impl stays unchanged without knowing the root.
    fn boundary_root(&self) -> Option<Arc<Path>> {
        None
    }

    /// The canonical additional authorized dirs (the fence's working_dirs as
    /// PathBuf). Default empty. The gate pairs this with workspace_root and
    /// is_within_bounds to decide whether a grep/glob path is outside and
    /// should Ask; the fence is the authority, the gate only asks.
    fn boundary_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// The writable subset of boundary_dirs.
    fn boundary_write_dirs(&self) -> Vec<PathBuf> {
        self.boundary_dirs()
    }

    /// Whether the fence refuses writes to the control paths the permission
    /// layer protects: the settings and permission stores, the credential
    /// files, and the skill and hook directories.
    ///
    /// The permission layer refuses such a write outright, and answers a
    /// command that merely names one without writing it, on the strength of
    /// this refusal. A fence that only grants writable roots cannot back the
    /// claim: its kernel has no rule that closes a path nested inside a
    /// granted root, so a control file inside the workspace stays writable and
    /// the user's answer still decides. Default false, which keeps asking.
    fn denies_control_writes(&self) -> bool {
        false
    }
}

mod boundary;
use boundary::validate_workspace_root;
pub use boundary::{
    BoundaryAccess, BoundaryGrant, boundary_grants_for, boundary_path_uses_parent,
    is_within_bounds, normalize_tool_path, path_args_for_boundary, remap_stale_session_tmpdir,
};
mod credentials;
pub use credentials::{CREDENTIAL_DIRS, CREDENTIAL_FILES, names_credential_path};
mod authority;
pub use authority::{AuthorityRoots, config_home_from_env, managed_root};
mod protected;
pub use protected::{
    ProtectedPathHits, fence_covers_all_hits, fence_denied_path, fence_denied_path_in,
    protected_path_hits, protected_path_hits_in,
};
use std::fs::create_dir_all;
use std::fs::read;
use std::fs::read_dir;
use std::sync::atomic::AtomicI64;

/// The kernel fence status after session construction. The composition root
/// checks this once to surface a user-visible notice when the fence did not
/// engage — the user must know their workspace is running unfenced, not learn
/// it from a diagnostic log they never open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FenceStatus {
    /// The kernel fence is active (Landlock enforced, Job Object assigned,
    /// seatbelt applied). Operations are confined.
    Enforced,
    /// The fence was attempted but the kernel did not enforce it (older
    /// kernel, unsupported ABI). Operations run unfenced.
    NotEnforced,
    /// The fence apply call itself failed (a system error). Operations run
    /// unfenced.
    Failed(String),
    /// No kernel fence exists for this platform/build (the stub backend,
    /// or enforce feature off). Operations run with path-only confinement.
    Unavailable,
}

impl FenceStatus {
    /// True when the kernel fence is NOT active — the user should be told.
    pub fn is_unfenced(&self) -> bool {
        !matches!(self, FenceStatus::Enforced)
    }

    /// A one-line human-readable notice for the unfenced case, or None when
    /// the fence is enforced.
    pub fn unfenced_notice(&self) -> Option<String> {
        match self {
            FenceStatus::Enforced => None,
            FenceStatus::NotEnforced => {
                Some("sandbox fence not enforced by the kernel; running unfenced".into())
            }
            FenceStatus::Failed(e) => {
                Some(format!("sandbox fence apply failed: {e}; running unfenced"))
            }
            FenceStatus::Unavailable => {
                Some("no kernel sandbox fence on this platform; running unfenced".into())
            }
        }
    }
}

/// The sandbox execution primitive a Tool wraps. Object-safe (PFut) so the
/// engine holds an Arc<dyn SandboxSession> and the concrete backend swaps
/// behind it. A session owns a workspace root (temp dir, user cwd, or a
/// linked git worktree); every operation is confined to that root by both an
/// application-level path resolver and the kernel fence (the kernel fence is
/// the real boundary).
pub trait SandboxSession: Send + Sync {
    /// The shell this backend starts for a command. A unix backend runs a
    /// POSIX shell; the Windows backend reports the interpreter it actually
    /// starts, which is what decides whether a command written for another
    /// shell needs translating before it is judged and run.
    fn shell(&self) -> Shell {
        Shell::Posix
    }

    /// The encoding this session's output streams use. It follows the actual
    /// interpreter rather than the host console's code page.
    fn output_encoding(&self) -> OutputEncoding {
        output_encoding_for_shell(self.shell())
    }

    /// The kernel fence status after construction. The composition root
    /// checks this once to surface a user-visible notice when the fence
    /// did not engage. Default returns Unavailable for backends that do
    /// not override (the stub).
    fn fence_status(&self) -> FenceStatus {
        FenceStatus::Unavailable
    }

    /// The backend label the host reports when its fence is enforced. A
    /// session without a kernel fence keeps the default label.
    fn backend_label(&self) -> &'static str {
        SANDBOX_LABEL_OFF
    }

    /// Downcast to the Containment query interface when the backend has a
    /// real fence. MacSeatbeltSession returns Some(self); stub backends
    /// return None. This avoids the double-trait-object problem: the gate
    /// holds an Arc<dyn SandboxSession> and asks for Containment through
    /// this method rather than trying to cast between two trait objects.
    fn as_containment(&self) -> Option<&dyn Containment> {
        None
    }

    /// Run a command inside the fence at the workspace root with the default
    /// resource fence (ExecConfig::default). stdout/stderr/exit_code are
    /// captured; the command cannot reach paths outside the workspace plus the
    /// system read-allowlist, and cannot reach the network unless the session was
    /// configured with a policy that opens it. Command interpretation is
    /// backend-defined (see module docs).
    fn exec(&self, command: &str) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.exec_with_config(command, ExecConfig::default())
    }

    /// Run a command with an explicit per-call resource fence. The fence:
    /// process_group + kill_on_drop + wall-clock timeout + whole-tree group
    /// kill on breach. The cpu and memory budgets are enforced only where a
    /// per-tree kernel primitive exists (the Windows job object, whose caps
    /// are session-fixed, so a per-call cpu or memory widening does not reach
    /// them); the unix backends lean on the wall timeout, since their
    /// per-spawn rlimit primitives are per user, not per tree. A Tool
    /// overrides per-call; wall_timeout_ms is the override every backend
    /// honors. Backends without a kernel fence return Unsupported.
    fn exec_with_config(
        &self,
        command: &str,
        config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>>;

    /// Run a command that streams its stdout line count to a shared counter
    /// while it executes, so a host can show "(12s · 14 lines)" on a
    /// long-running bash chip. The counter is an AtomicI64 the backend
    /// updates as stdout chunks arrive; -1 means "no output yet / not
    /// streaming" (the host shows no line count), 0+ is the running newline
    /// count. Default delegates to exec (no streaming, counter untouched) —
    /// only streaming backends override. Same fence + timeout + tree-kill
    /// invariants as exec_with_config.
    fn exec_streaming(
        &self,
        command: &str,
        _lines: Arc<AtomicI64>,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.exec(command)
    }

    /// Streaming exec under an explicit per-call fence. A caller that has its
    /// own wall budget uses this rather than the session default, and a
    /// backend without streaming still honours the config through the
    /// non-streaming path.
    fn exec_streaming_with_config(
        &self,
        command: &str,
        _lines: Arc<AtomicI64>,
        config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.exec_with_config(command, config)
    }

    /// Streaming exec that also feeds the command's raw output to a capture
    /// while the command runs.
    ///
    /// The point of the receiver is that the bytes reach the host before the
    /// result is bounded, so the caller keeps everything the command printed,
    /// not only the part that fits the context. A backend that reads its pipes
    /// itself hands each chunk over as it arrives and honours the verdict.
    ///
    /// The default below runs the ordinary way and hands nothing over, so a
    /// backend that does not override it captures nothing. A result handed
    /// over after the command ended would be the bounded copy rather than the
    /// stream, could not stop a producer that filled the capture, and could
    /// not be called raw when the platform decoded the pipe into text.
    fn exec_streaming_captured(
        &self,
        command: &str,
        lines: Arc<AtomicI64>,
        config: ExecConfig,
        _receiver: Option<Arc<dyn RawOutputReceiver>>,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.exec_streaming_with_config(command, lines, config)
    }

    /// Emit an audit line when the kernel fence is not active, so the
    /// unfenced gap is visible per-operation. Bound to fence_status(),
    /// not to "remember to write the line in each impl" — any backend
    /// reporting an unfenced status (NotEnforced / Failed / Unavailable)
    /// automatically audits, and a new backend that forgets to override
    /// inherits the default and still audits. op is the per-call context.
    fn audit_unfenced(&self, op: &str) {
        if let Some(notice) = self.fence_status().unfenced_notice() {
            tracing::warn!("sandbox audit [{op}]: {notice}");
        }
    }

    /// Read a file under the workspace, up to max_bytes. Paths outside the
    /// workspace are refused (application-level guard supplements the kernel
    /// fence; the kernel fence is the real boundary). Default resolves the
    /// path then reads, auditing first when the fence is unfenced; backends
    /// with a different resolver override resolve().
    fn read_file(&self, path: &str, max_bytes: usize) -> PFut<'_, Result<Vec<u8>, SandboxError>> {
        let resolved = match self.resolve(path) {
            Ok(p) => p,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        Box::pin(async move {
            self.audit_unfenced("read");
            let bytes = read(&resolved)?;
            if bytes.len() > max_bytes {
                Ok(bytes[..max_bytes].to_vec())
            } else {
                Ok(bytes)
            }
        })
    }

    /// Write bytes to a file under the workspace. Path escapes are refused by
    /// the same resolve() guard as read_file; the kernel fence is the real
    /// boundary. Takes owned bytes so an async backend moves them without clone.
    /// The write does not follow a link in the final component, so a link
    /// swapped in between resolution and the write cannot redirect the bytes.
    fn write_file(&self, path: &str, content: Vec<u8>) -> PFut<'_, Result<(), SandboxError>> {
        let resolved = match self.resolve_write(path) {
            Ok(p) => p,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        Box::pin(async move {
            self.audit_unfenced("write");
            if let Some(parent) = resolved.parent() {
                create_dir_all(parent)?;
            }
            write_no_follow(&resolved, &content)?;
            Ok(())
        })
    }

    /// List a directory under the workspace.
    fn list_dir(&self, path: &str) -> PFut<'_, Result<Vec<DirEntry>, SandboxError>> {
        let resolved = match self.resolve(path) {
            Ok(p) => p,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        Box::pin(async move {
            self.audit_unfenced("list");
            let mut entries = Vec::new();
            for entry in read_dir(&resolved)? {
                let entry = entry?;
                entries.push(DirEntry {
                    name: entry.file_name().to_string_lossy().into_owned(),
                    is_dir: entry.file_type().map(|t| t.is_dir()).unwrap_or(false),
                });
            }
            Ok(entries)
        })
    }

    /// True when the path exists under the workspace.
    fn path_exists(&self, path: &str) -> PFut<'_, Result<bool, SandboxError>> {
        let resolved = match self.resolve(path) {
            Ok(p) => p,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        Box::pin(async move {
            self.audit_unfenced("exists");
            Ok(resolved.exists())
        })
    }

    /// The workspace root (a temp dir, user cwd, or linked worktree owned by
    /// this session). Returns an owned Arc so a runtime fence swap (worktree
    /// enter narrows the root; exit restores it) can change the reported root
    /// without a borrow tied to self — a &Path return cannot outlive an
    /// interior-mutable swap.
    fn workspace_root(&self) -> Arc<Path>;

    /// The session's own scratch directory, when the backend creates one.
    ///
    /// The child runs with it as TMPDIR and the fence opens it for writing, so
    /// a user reading the boundary would otherwise see a writable path the
    /// report never names. Default None: a backend that confines writes to the
    /// workspace root alone has no directory to report.
    fn scratch_dir(&self) -> Option<PathBuf> {
        None
    }

    /// The shared temporary roots this backend's fence already grants, in
    /// addition to the workspace and the scratch directory.
    ///
    /// The answer belongs to the backend because two fences of the same
    /// product can differ here. A ruleset that opens the system temp root
    /// leaves a tool that writes there inside the fence, so the gate has
    /// nothing to ask. A path-based ruleset that grants only the workspace and
    /// the scratch directory leaves the same write outside, and reporting it
    /// as inside would let the gate approve a call the kernel then refuses.
    /// Default empty: a backend that grants nothing shared says so by saying
    /// nothing.
    fn shared_temp_roots(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Resolve a logical path against the workspace root, refusing escapes
    /// (absolute paths are rejected; .. is collapsed and must stay inside).
    /// The application guard supplements the kernel fence; under the no-op
    /// stub this resolver is the only boundary. Default joins against
    /// workspace_root() and canonicalizes via dunce (no UNC prefix on
    /// Windows, so starts_with comparisons hold). workspace_root() must
    /// return a canonical path (backends canonicalize at construction) — the
    /// canonicalized resolved path is compared against it, so a non-canonical
    /// root (e.g. a raw temp_dir() symlink on macOS) would falsely fail.
    /// Backends that authorize external dirs (mac seatbelt's add_working_dir)
    /// override to admit absolute paths landing in an allowed root.
    fn resolve(&self, path: &str) -> Result<PathBuf, SandboxError> {
        let workspace = self.workspace_root();
        validate_workspace_root(&workspace)?;
        let p = normalize_host_path(path);
        if p.is_absolute() {
            return Err(SandboxError::PathTraversal(format!(
                "path must be workspace-relative, got absolute: {path}"
            )));
        }
        let joined = workspace.join(&p);
        // A link inside the workspace can name a target outside it, and a
        // dangling link names a file that does not exist yet. Resolving the
        // whole path follows those links; an unresolvable path fails closed
        // rather than being admitted at its spelling.
        let canonical = normalize_tool_path(&joined).ok_or_else(|| {
            SandboxError::PathTraversal(format!("path cannot be resolved: {path}"))
        })?;
        if !canonical.starts_with(&*workspace) {
            return Err(SandboxError::PathTraversal(format!(
                "path escapes workspace: {path}"
            )));
        }
        Ok(canonical)
    }

    /// Resolve a write target. Backends with read-only external directories
    /// override this so write_file cannot reuse a read grant.
    fn resolve_write(&self, path: &str) -> Result<PathBuf, SandboxError> {
        self.resolve(path)
    }

    /// Narrow the fence to a linked worktree plus allow-back the repo .git so
    /// git ops can read/write objects and refs (the main working tree stays
    /// fenced out — the kernel fence is the real isolation). The worktree
    /// profile also read-allows .git/config (git needs repo config) while
    /// keeping the write deny (blocks credential-helper insertion). Returns a
    /// guard whose Drop restores the pre-narrow fence. Backends without a
    /// runtime-mutable fence return Unsupported.
    fn restrict_to_worktree(
        &self,
        _worktree: &Path,
        _git_common_dir: &Path,
    ) -> Result<WorktreeFenceGuard, SandboxError> {
        Err(SandboxError::Unsupported(
            "runtime fence narrowing needs a mutable backend".into(),
        ))
    }

    /// The count of in-flight exec spawns. A worktree enter refuses while this
    /// is non-zero (a long-running spawn keeps its wide-fence profile alive
    /// and could still write the main tree after the narrow). Backends that do
    /// not track in-flight spawns return 0 (the worktree enter then trusts the
    /// caller to have no backgrounded commands).
    fn active_exec_count(&self) -> usize {
        0
    }

    /// Add a directory the sandboxed agent may touch beyond the workspace
    /// root. The path is canonicalized + validated as a directory by the
    /// backend; the kernel fence (the seatbelt profile's allow-back) is
    /// re-derived so the next exec sees it. Idempotent — adding a dir twice
    /// is the same as once. Backends without a runtime-mutable fence return
    /// Unsupported (the directory is not granted).
    fn add_working_dir(&self, _path: &str) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "additional working dirs need a runtime-mutable sandbox fence".into(),
        ))
    }

    /// Add a read-only directory beyond the workspace root. Write resolution
    /// and the kernel write allow-back must continue to reject it.
    fn add_reading_dir(&self, _path: &str) -> Result<(), SandboxError> {
        Err(SandboxError::Unsupported(
            "additional read dirs need a runtime-mutable sandbox fence".into(),
        ))
    }

    /// Remove a previously-added directory. No-op when the path was never
    /// added. Implementations remove matching read-only and read-write grants.
    fn remove_working_dir(&self, _path: &str) {}

    /// The canonicalized paths of the directories added at runtime (not
    /// counting the workspace root). Empty when the backend has no
    /// runtime-mutable fence or none have been added.
    fn working_dirs(&self) -> Vec<String> {
        Vec::new()
    }

    /// The read-only subset of runtime-added directories.
    fn reading_dirs(&self) -> Vec<String> {
        Vec::new()
    }

    /// The read-write subset of runtime-added directories.
    fn writing_dirs(&self) -> Vec<String> {
        self.working_dirs()
    }
    /// Replace the current skill's extra mach services; clear reverts to base.
    fn set_extra_mach_services(&self, _services: &[String]) {}
    /// Remove all extra mach services granted to the current skill.
    fn clear_extra_mach_services(&self) {}
    /// Grant app-launch for the current skill; clear_skill_grants revokes it.
    fn grant_app_launch(&self) {}
    /// Reset skill entitlements before another skill becomes active.
    fn clear_skill_grants(&self) {}

    /// Scan OS deny log for authorizable mach-service candidates. Blocks.
    fn discover_authorizable(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests;
