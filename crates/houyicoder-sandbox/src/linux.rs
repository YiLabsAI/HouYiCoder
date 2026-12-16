//! Linux sandbox session: a per-spawn Landlock fence through the main
//! binary's sandbox entrypoint.
//!
//! Each exec re-executes the daemon's own binary with the sandbox marker,
//! passes the live grant set in argv, and the fence applies a Landlock
//! ruleset to itself before exec-ing the command shell: the fence covers the
//! spawned tree only, never the daemon. Construction probes the same
//! entrypoint for FenceStatus; unfenced, exec runs directly with an audit
//! line and the path resolver remains the boundary.

use crate::SANDBOX_ENTRYPOINT;
use crate::output_capture::{CapturedOutput, DRAIN_GRACE, capture, pipe_streams};
use crate::runtime_dirs::RuntimeDirs;
use crate::shell_selection::ShellProgram;
use crate::timeout::message;
use houyicoder_api::capture::RawOutputReceiver;
use houyicoder_api::sandbox::{
    Containment, Coverage, FenceCapability, FenceStatus, NetworkPolicy, SandboxSession, SideEffect,
    normalize_tool_path, remap_stale_session_tmpdir,
};
use houyicoder_async::PFut;
use houyicoder_context::{ExecConfig, ExecResult, SandboxError};
use houyicoder_platform::host::text::OutputEncoding;
use houyicoder_protocol::frontend::status::SANDBOX_LABEL_LINUX_LANDLOCK;
use houyicoder_resilience::resource_breaker::ResourceBreaker;
use nix::sys::signal::Signal;
use nix::sys::signal::kill;
use nix::unistd::Pid;
use std::env::current_exe;
use std::env::temp_dir;
use std::env::var_os;
use std::ffi::OsString;
use std::fs::create_dir;
use std::fs::remove_dir_all;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::process::id;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;
use tokio::time::timeout;

/// A Linux sandbox session. The workspace is the user's project dir (Guarded
/// mode) or a temp dir this session owns; Drop removes only an owned one.
/// The fence lives in the spawned binary, so the daemon itself is never
/// restricted and directory grants given mid-session reach the next command.
pub struct LinuxLandlockSession {
    workspace: PathBuf,
    owned: bool,
    fence: FenceStatus,
    /// Scratch dir this session always owns: exported as TMPDIR so heredoc
    /// and mktemp writes land inside the fence, which grants nothing under
    /// the shared system temp root. Removed on Drop.
    tmpdir: PathBuf,
    /// Runtime directory grants, re-read at every spawn so a consent given
    /// mid-session widens the next command's fence.
    dirs: RuntimeDirs,
    /// Advances when a directory grant changes the set the fence confines.
    /// A caller that installs a grant reads it before and after, so an
    /// install the fence did not apply is caught rather than reported as
    /// saved.
    revision: AtomicU64,
}

/// Mint the per-session scratch dir under the system temp root. The leaf is
/// short on purpose: build tools put their Unix-domain socket under TMPDIR, and
/// a long temp path pushes those past SUN_LEN, failing every build in the
/// session. pid plus a per-process counter keeps names unique within a boot;
/// create_dir is the collision check, so a leftover name is stepped over.
fn session_tmpdir() -> Result<PathBuf, SandboxError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = temp_dir().join(format!("hy-tmp-{}-{n:x}", id()));
        match create_dir(&dir) {
            Ok(()) => {
                return dunce::canonicalize(&dir)
                    .map_err(|e| SandboxError::Io(format!("tmpdir canonicalize: {e}")));
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

impl LinuxLandlockSession {
    /// Create a session rooted at the user's project dir. The dir is
    /// canonicalized through dunce so symlinks do not trip the path
    /// resolver. The user's directory is never removed on Drop. Construction
    /// probes the fence entrypoint once; the status answers fence_status and decides
    /// whether exec routes through the fence entrypoint or runs with an audit line.
    pub fn new_in_cwd(cwd: &Path) -> Result<Self, SandboxError> {
        let workspace = dunce::canonicalize(cwd)
            .map_err(|e| SandboxError::Io(format!("cwd canonicalize: {e}")))?;
        let fence = probe_fence(&workspace);
        Ok(Self {
            workspace,
            owned: false,
            fence,
            tmpdir: session_tmpdir()?,
            dirs: RuntimeDirs::default(),
            revision: AtomicU64::new(0),
        })
    }

    /// Create a session rooted at a fresh temp dir this session owns. Drop
    /// removes it. Used by tests and as a fallback when no cwd is available.
    pub fn new() -> Result<Self, SandboxError> {
        static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);
        // create_dir, not create_dir_all: the name is short and predictable, so
        // a leftover from a crashed process must be stepped over rather than
        // adopted. Adopting it would let Drop delete another session's files.
        let workspace = loop {
            let candidate = temp_dir().join(format!(
                "hy-work-{}-{:x}",
                id(),
                WORKSPACE_COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            match create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };
        let fence = probe_fence(&workspace);
        Ok(Self {
            workspace,
            owned: true,
            fence,
            tmpdir: session_tmpdir()?,
            dirs: RuntimeDirs::default(),
            revision: AtomicU64::new(0),
        })
    }

    /// No-op: this backend has no per-spawn hook to consult a breaker from, so
    /// the wall-timeout plus kill_on_drop are the resource fence. Present for
    /// PlatformSession parity.
    #[must_use]
    pub fn with_breaker(self, _breaker: Arc<ResourceBreaker>) -> Self {
        self
    }

    /// No-op: the path fence carries no network ruleset yet, so a posture set
    /// here cannot be honored. Present for PlatformSession parity; the gap is
    /// visible through would_block answering None for network effects.
    #[must_use]
    pub fn with_network(self, _network: NetworkPolicy) -> Self {
        self
    }

    /// No-op: this host runs its own shell, so there is no program to select.
    /// Present for PlatformSession parity; a settings value naming a Windows
    /// shell is reported by the selection before it reaches this session.
    #[must_use]
    pub fn with_shell_program(self, _program: Option<ShellProgram>) -> Self {
        self
    }

    /// The program and the arguments that select the fence entrypoint. An
    /// explicit environment override wins (a packager may ship a separate
    /// helper); otherwise the running binary re-enters its own sandbox
    /// entrypoint, so the product ships one executable per platform.
    fn fence_program() -> Option<(PathBuf, Vec<OsString>)> {
        if let Some(path) = var_os("HOUYICODER_SANDBOX_HELPER") {
            return Some((PathBuf::from(path), Vec::new()));
        }
        let executable = current_exe().ok()?;
        Some((executable, vec![OsString::from(SANDBOX_ENTRYPOINT)]))
    }

    fn resolve_path(&self, path: &str, include_read_only: bool) -> Result<PathBuf, SandboxError> {
        let supplied = Path::new(path);
        let base = if supplied.is_absolute() {
            supplied.to_path_buf()
        } else {
            self.workspace.join(path)
        };
        let base = remap_stale_session_tmpdir(&base, &self.tmpdir).unwrap_or(base);
        let canonical = normalize_tool_path(&base).ok_or_else(|| {
            SandboxError::PathTraversal(format!("path cannot be resolved: {path}"))
        })?;
        if canonical.starts_with(&self.workspace) || canonical.starts_with(&self.tmpdir) {
            return Ok(canonical);
        }
        if self.dirs.allows_write(&canonical) {
            return Ok(canonical);
        }
        if include_read_only && self.dirs.allows_read(&canonical) {
            return Ok(canonical);
        }
        Err(SandboxError::PathTraversal(format!(
            "path escapes workspace + authorized dirs: {path}"
        )))
    }

    /// The fence entrypoint argv for one command: the workspace and the session
    /// scratch dir as write grants, every runtime write grant, every read-only
    /// grant, then the command after the separator. Split out of exec_inner so
    /// the argv shape is testable without a spawn: this list IS the kernel
    /// grant set, and a path the resolver admits but this list omits would be
    /// fenced away at spawn time.
    fn fence_argv(&self, command: &str) -> Vec<OsString> {
        let mut argv: Vec<OsString> = vec![
            "--write".into(),
            self.workspace.as_os_str().to_os_string(),
            "--write".into(),
            self.tmpdir.as_os_str().to_os_string(),
        ];
        for dir in self.dirs.read_write() {
            argv.push("--write".into());
            argv.push(dir.into_os_string());
        }
        for dir in self.dirs.read_only() {
            argv.push("--read".into());
            argv.push(dir.into_os_string());
        }
        argv.push("--".into());
        argv.push(command.into());
        argv
    }

    /// Run one command. Fenced, the fence entrypoint is spawned with the live grant
    /// set in argv; unfenced, the shell is spawned directly after an audit
    /// line. Both paths share the cwd, the pipes, the scratch TMPDIR, the
    /// process group, kill_on_drop and the wall timeout. The cpu, address
    /// space and process count budgets are not passed to the fence entrypoint: their
    /// per-spawn rlimit semantics are per user, not per tree, so the wall
    /// timeout plus the group kill below are the resource fence here.
    #[expect(clippy::disallowed_methods, reason = "infra spawn, not model-driven")]
    async fn exec_inner(
        &self,
        command: String,
        config: ExecConfig,
        receiver: Option<Arc<dyn RawOutputReceiver>>,
    ) -> Result<ExecResult, SandboxError> {
        let wall = Duration::from_millis(config.wall_timeout_ms);
        let fence = if matches!(self.fence, FenceStatus::Enforced) {
            Self::fence_program()
        } else {
            None
        };
        let mut cmd = match fence {
            Some((program, prefix)) => {
                let mut cmd = tokio::process::Command::new(program);
                cmd.args(prefix);
                cmd.args(self.fence_argv(&command));
                cmd
            }
            None => {
                tracing::warn!(
                    "sandbox audit: landlock fence NOT enforced; running unfenced (wall={}ms)",
                    config.wall_timeout_ms
                );
                let shell = if Path::new("/bin/bash").is_file() {
                    "/bin/bash"
                } else {
                    "/bin/sh"
                };
                let mut cmd = tokio::process::Command::new(shell);
                cmd.arg("-c").arg(&command);
                cmd
            }
        };
        // Export the session scratch dir as TMPDIR so heredoc temp files and
        // tools that honor TMPDIR land inside the fence; the shared system
        // temp root is never granted. TMPPREFIX routes zsh heredoc temps
        // there too. Set explicitly rather than inherited, since the parent
        // TMPDIR points outside the fence.
        let tmpdir_str = self.tmpdir.to_string_lossy().into_owned();
        cmd.env("TMPDIR", &tmpdir_str)
            .env("TMPPREFIX", format!("{tmpdir_str}/zsh"))
            .current_dir(&self.workspace);
        pipe_streams(&mut cmd);
        cmd.kill_on_drop(true);
        cmd.process_group(0);
        let child = cmd
            .spawn()
            .map_err(|e| SandboxError::SandboxUnavailable(format!("spawn: {e}")))?;
        // After process_group(0) the child's group id equals its pid. The
        // guard reaps the whole tree on every exit path: kill_on_drop only
        // reaches the direct child, so without it a wall timeout or a
        // dropped future would leave grandchildren running.
        let pgid = child.id().unwrap_or(0) as i32;
        let _tree_guard = TreeKillGuard { pgid };
        // The bytes land in collected as they arrive, so a wall-clock stop
        // still reports what the command printed before it was cut off.
        let collected = CapturedOutput::new(OutputEncoding::Utf8);
        let outcome = timeout(
            wall,
            capture(child, None, &collected, DRAIN_GRACE, receiver.as_deref()),
        )
        .await;
        match outcome {
            Ok(Ok(output)) => Ok(exec_result_from_output(output)),
            Ok(Err(e)) => Err(SandboxError::Io(format!("drain: {e}"))),
            Err(_elapsed) => Err(collected.timeout_error(message(config.wall_timeout_ms))),
        }
    }
}

/// Map a finished child's raw output onto the exec answer. Split out of
/// exec_inner so the stream and exit-code mapping is testable without a
/// spawn: a signal death reports a None code, and the lossy conversion is
/// what every caller sees.
fn exec_result_from_output(output: Output) -> ExecResult {
    ExecResult {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        exit_code: output.status.code(),
    }
}

/// Group kill on drop: SIGKILL every process in the child's group, so a
/// timeout or a cancelled future does not leave fenced grandchildren burning
/// CPU and holding locks after the daemon has already returned.
struct TreeKillGuard {
    pgid: i32,
}

impl Drop for TreeKillGuard {
    fn drop(&mut self) {
        if self.pgid > 0 {
            let _ = kill(Pid::from_raw(-self.pgid), Signal::SIGKILL);
        }
    }
}

impl Default for LinuxLandlockSession {
    fn default() -> Self {
        Self::new().expect("linux sandbox session")
    }
}

impl Drop for LinuxLandlockSession {
    fn drop(&mut self) {
        if self.owned {
            let _result = remove_dir_all(&self.workspace);
        }
        // The scratch dir is always created by this session, so it is always
        // removed here. Best-effort; never panic.
        let _result = remove_dir_all(&self.tmpdir);
    }
}

/// Map the fence entrypoint probe's answer word onto the fence status. Split out of
/// probe_fence so every branch of the fence entrypoint protocol is testable without a
/// Linux host or a spawned fence_entrypoint: the word set is the contract between the
/// daemon and the fence entrypoint binary, and an unrecognized word must land in
/// Failed with the reason, never be mistaken for a working fence.
#[cfg(feature = "enforce")]
fn fence_from_probe(word: &str) -> FenceStatus {
    match word.trim() {
        "enforced" => FenceStatus::Enforced,
        "enforced-partial" => {
            tracing::warn!(
                "sandbox audit: landlock enforced with a degraded kernel ABI; some filesystem rights are not restricted"
            );
            FenceStatus::Enforced
        }
        "not-enforced" => {
            tracing::warn!(
                "sandbox audit: landlock supported but ruleset not enforced; running unfenced"
            );
            FenceStatus::NotEnforced
        }
        "unavailable" => {
            tracing::warn!("sandbox audit: landlock unavailable on this kernel; running unfenced");
            FenceStatus::Unavailable
        }
        other => {
            let reason = other.strip_prefix("failed:").unwrap_or(other).to_string();
            tracing::warn!("sandbox audit: landlock apply failed: {reason}; running unfenced");
            FenceStatus::Failed(reason)
        }
    }
}

/// Ask the fence entrypoint whether it can enforce on this kernel. The answer maps one
/// to one onto FenceStatus; a missing fence_entrypoint, a refused spawn or a non-zero
/// exit all land in Failed so the composition root surfaces the gap instead
/// of silently degrading.
#[cfg(feature = "enforce")]
fn probe_fence(workspace: &Path) -> FenceStatus {
    let Some((program, prefix)) = LinuxLandlockSession::fence_program() else {
        tracing::warn!(
            "sandbox audit: fence entrypoint not found beside the daemon; running unfenced"
        );
        return FenceStatus::Failed("fence entrypoint not found".into());
    };
    #[expect(clippy::disallowed_methods, reason = "infra spawn, not model-driven")]
    let probe = std::process::Command::new(&program)
        .args(prefix)
        .arg("--probe")
        .arg("--write")
        .arg(workspace)
        .output();
    match probe {
        Ok(output) if output.status.success() => {
            fence_from_probe(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(output) => {
            let reason = format!("probe exited with {}", output.status);
            tracing::warn!(
                "sandbox audit: fence entrypoint probe failed: {reason}; running unfenced"
            );
            FenceStatus::Failed(reason)
        }
        Err(e) => {
            tracing::warn!(
                "sandbox audit: fence entrypoint probe spawn failed: {e}; running unfenced"
            );
            FenceStatus::Failed(format!("probe spawn: {e}"))
        }
    }
}

#[cfg(not(feature = "enforce"))]
fn probe_fence(_workspace: &Path) -> FenceStatus {
    FenceStatus::Unavailable
}

impl SandboxSession for LinuxLandlockSession {
    fn fence_status(&self) -> FenceStatus {
        self.fence.clone()
    }

    fn backend_label(&self) -> &'static str {
        SANDBOX_LABEL_LINUX_LANDLOCK
    }

    fn as_containment(&self) -> Option<&dyn Containment> {
        Some(self)
    }

    fn exec_with_config(
        &self,
        command: &str,
        config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        let command = command.to_string();
        Box::pin(async move { self.exec_inner(command, config, None).await })
    }

    fn exec_streaming_captured(
        &self,
        command: &str,
        _lines: Arc<AtomicI64>,
        config: ExecConfig,
        receiver: Option<Arc<dyn RawOutputReceiver>>,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        let command = command.to_string();
        Box::pin(async move { self.exec_inner(command, config, receiver).await })
    }

    fn workspace_root(&self) -> Arc<Path> {
        Arc::from(self.workspace.clone())
    }

    fn scratch_dir(&self) -> Option<PathBuf> {
        Some(self.tmpdir.clone())
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, SandboxError> {
        self.resolve_path(path, true)
    }

    fn resolve_write(&self, path: &str) -> Result<PathBuf, SandboxError> {
        self.resolve_path(path, false)
    }

    fn add_working_dir(&self, path: &str) -> Result<(), SandboxError> {
        if self.dirs.add_write(path)? {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn add_reading_dir(&self, path: &str) -> Result<(), SandboxError> {
        if self.dirs.add_read(path)? {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn remove_working_dir(&self, path: &str) {
        if self.dirs.remove(path) {
            self.revision.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn working_dirs(&self) -> Vec<String> {
        self.dirs.all_strings()
    }

    fn reading_dirs(&self) -> Vec<String> {
        self.dirs
            .read_only()
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }

    fn writing_dirs(&self) -> Vec<String> {
        self.dirs
            .read_write()
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    }
}

/// Map fence state and grant lists onto the coverage answer. Split out of
/// the trait impl so the mapping is testable without a live fence: the roots
/// a Fenced answer certifies must equal the grant set the next fence_entrypoint spawn
/// receives in argv. The session scratch dir is granted too but is not a
/// user-authorized root, so it is not listed.
fn coverage_for(fence: &FenceStatus, workspace: &Path, dirs: &RuntimeDirs) -> Coverage {
    if matches!(fence, FenceStatus::Enforced) {
        let mut roots = vec![workspace.to_path_buf()];
        roots.extend(dirs.read_write());
        Coverage::Fenced {
            writable_roots: roots,
        }
    } else {
        Coverage::Unfenced
    }
}

impl Containment for LinuxLandlockSession {
    /// Fenced, the writable roots are the workspace plus every runtime write
    /// grant; the next fence_entrypoint spawn receives these plus the session scratch
    /// dir, so the certified set is never wider than the kernel grant set.
    /// Unfenced, the gate keeps asking for consent because the resolver is
    /// the only boundary. The answer certifies path containment only: this
    /// backend imposes no network ruleset, so egress from a fenced command is
    /// not contained.
    fn coverage(&self) -> Coverage {
        coverage_for(&self.fence, &self.workspace, &self.dirs)
    }

    /// Landlock is a path-based ruleset: it confines where a process reads
    /// and writes, and imposes no network ruleset at all. The network axis
    /// therefore stays open here even while the filesystem axes are
    /// confined, so no gate premise may rest on the fence for egress.
    fn capability(&self) -> FenceCapability {
        let enforced = matches!(self.fence, FenceStatus::Enforced);
        FenceCapability {
            writes: enforced,
            reads: enforced,
            network: false,
        }
    }

    fn capability_revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    fn would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests;
