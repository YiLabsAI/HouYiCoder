//! A decorator over the OS sandbox session that delegates text read and
//! write to the connected editor client when it declared the matching
//! capability at initialize. The host never gives up its boundary: every
//! path is resolved through the inner session first, a write still persists on
//! disk through it, and an absent, closed, or failing client falls back to
//! the inner session. Command execution and everything else forward
//! unchanged; only text file reads and writes cross to the client.

use std::path::{Path, PathBuf};
use std::str;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;

use houyicoder_api::capture::RawOutputReceiver;
use houyicoder_api::sandbox::{Containment, FenceStatus, SandboxSession, WorktreeFenceGuard};
use houyicoder_api::shell::Shell;
use houyicoder_async::PFut;
use houyicoder_context::{DirEntry, ExecConfig, ExecResult, SandboxError};
use houyicoder_platform::host::text::OutputEncoding;
use tokio::fs::metadata;

pub(crate) mod bridge;

pub use bridge::{ClientFsBridge, ClientFsRequest};

#[cfg(test)]
mod tests;

/// Files larger than this stay on the disk read. A whole-buffer client reply
/// above the frame limit closes the connection, so a file already past this
/// size is not delegated. It sits well below the eight-mebibyte frame limit to
/// leave room for protocol overhead.
const MAX_DELEGATED_READ_BYTES: u64 = 4 * 1024 * 1024;

/// A sandbox session that delegates text read and write to the connected
/// editor client while forwarding every other operation to the wrapped
/// session.
///
/// The wrapped session stays the trust boundary: a delegated read or write
/// still resolves its path through it first, and the write still persists on
/// disk through it, so the shell and the file tools never read stale bytes.
/// Delegation is best effort — an absent client, a closed connection, or a
/// client that declines the call falls back to the wrapped session.
pub struct ClientFsSession {
    inner: Arc<dyn SandboxSession>,
    bridge: ClientFsBridge,
}

impl ClientFsSession {
    /// Wrap an existing session so text read and write try the client first.
    pub fn new(inner: Arc<dyn SandboxSession>, bridge: ClientFsBridge) -> Self {
        Self { inner, bridge }
    }
}

impl SandboxSession for ClientFsSession {
    fn shell(&self) -> Shell {
        self.inner.shell()
    }

    fn output_encoding(&self) -> OutputEncoding {
        self.inner.output_encoding()
    }

    fn fence_status(&self) -> FenceStatus {
        self.inner.fence_status()
    }

    fn as_containment(&self) -> Option<&dyn Containment> {
        self.inner.as_containment()
    }

    fn exec(&self, command: &str) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.inner.exec(command)
    }

    fn exec_with_config(
        &self,
        command: &str,
        config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.inner.exec_with_config(command, config)
    }

    fn exec_streaming(
        &self,
        command: &str,
        lines: Arc<AtomicI64>,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.inner.exec_streaming(command, lines)
    }

    fn exec_streaming_with_config(
        &self,
        command: &str,
        lines: Arc<AtomicI64>,
        config: ExecConfig,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.inner
            .exec_streaming_with_config(command, lines, config)
    }

    fn exec_streaming_captured(
        &self,
        command: &str,
        lines: Arc<AtomicI64>,
        config: ExecConfig,
        receiver: Option<Arc<dyn RawOutputReceiver>>,
    ) -> PFut<'_, Result<ExecResult, SandboxError>> {
        self.inner
            .exec_streaming_captured(command, lines, config, receiver)
    }

    /// Read a file's text. The path is resolved through the inner session
    /// first, which refuses an escape before any client sees it. A connected
    /// client that declared read-text-file returns its buffer, so an unsaved
    /// edit is read; otherwise, or on any client failure, the inner session
    /// reads from disk. The max_bytes bound is enforced on the returned text
    /// so a client that ignores the hint cannot exceed the caller's budget.
    fn read_file(&self, path: &str, max_bytes: usize) -> PFut<'_, Result<Vec<u8>, SandboxError>> {
        let resolved = match self.inner.resolve(path) {
            Ok(p) => p,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        // A client that declared no text read is never asked: the inner session
        // reads from disk.
        if !self.bridge.reads() {
            let inner = Arc::clone(&self.inner);
            let path = path.to_string();
            return Box::pin(async move { inner.read_file(&path, max_bytes).await });
        }
        let bridge = self.bridge.clone();
        let inner = Arc::clone(&self.inner);
        let path = path.to_string();
        Box::pin(async move {
            // A file already larger than the delegated reply budget cannot fit
            // a whole buffer in one frame, and a reply past the frame limit
            // closes the connection. Such a read stays on disk. A path absent
            // from disk fails the stat and still delegates, since the client
            // may hold a buffer for a file that was never saved.
            if let Ok(meta) = metadata(&resolved).await
                && meta.len() > MAX_DELEGATED_READ_BYTES
            {
                tracing::debug!(
                    bytes = meta.len(),
                    "file read stays on disk: file exceeds the delegated reply budget"
                );
                return inner.read_file(&path, max_bytes).await;
            }
            if let Some(bytes) = bridge.read_text(&resolved, max_bytes).await {
                return Ok(bytes);
            }
            inner.read_file(&path, max_bytes).await
        })
    }

    /// Write a file. When the client declared write-text-file it is asked to
    /// persist the text first, while disk still holds the old content, so it
    /// captures the true pre-edit baseline, records the change in its review
    /// list, and runs its format-on-save. Only a client that did not take the
    /// write (none attached, declined, failed, or a non-UTF-8 body a buffer
    /// cannot hold) leaves the bytes to be persisted through the wrapped
    /// session. The path is still resolved through the wrapped session first,
    /// so a write that escapes the workspace is refused before any client
    /// sees it.
    fn write_file(&self, path: &str, content: Vec<u8>) -> PFut<'_, Result<(), SandboxError>> {
        let resolved = match self.inner.resolve_write(path) {
            Ok(p) => p,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        // A client that declared no text write is never told: the write persists
        // on disk through the wrapped session.
        if !self.bridge.writes() {
            let inner = Arc::clone(&self.inner);
            let path = path.to_string();
            return Box::pin(async move { inner.write_file(&path, content).await });
        }
        let bridge = self.bridge.clone();
        let inner = Arc::clone(&self.inner);
        let path = path.to_string();
        Box::pin(async move {
            // Ask the client first, while disk still holds the old content, so
            // the client captures the true baseline and records the change.
            let text = str::from_utf8(&content).ok().map(str::to_string);
            if let Some(text) = text
                && bridge.write_text(&resolved, &text).await
            {
                return Ok(());
            }
            // No client took it: persist on disk through the wrapped session.
            inner.write_file(&path, content).await
        })
    }

    fn list_dir(&self, path: &str) -> PFut<'_, Result<Vec<DirEntry>, SandboxError>> {
        self.inner.list_dir(path)
    }

    fn path_exists(&self, path: &str) -> PFut<'_, Result<bool, SandboxError>> {
        self.inner.path_exists(path)
    }

    fn workspace_root(&self) -> Arc<Path> {
        self.inner.workspace_root()
    }

    fn scratch_dir(&self) -> Option<PathBuf> {
        self.inner.scratch_dir()
    }

    fn shared_temp_roots(&self) -> Vec<PathBuf> {
        self.inner.shared_temp_roots()
    }

    fn resolve(&self, path: &str) -> Result<PathBuf, SandboxError> {
        self.inner.resolve(path)
    }

    fn resolve_write(&self, path: &str) -> Result<PathBuf, SandboxError> {
        self.inner.resolve_write(path)
    }

    fn restrict_to_worktree(
        &self,
        worktree: &Path,
        git_common_dir: &Path,
    ) -> Result<WorktreeFenceGuard, SandboxError> {
        self.inner.restrict_to_worktree(worktree, git_common_dir)
    }

    fn active_exec_count(&self) -> usize {
        self.inner.active_exec_count()
    }

    fn add_working_dir(&self, path: &str) -> Result<(), SandboxError> {
        self.inner.add_working_dir(path)
    }

    fn add_reading_dir(&self, path: &str) -> Result<(), SandboxError> {
        self.inner.add_reading_dir(path)
    }

    fn remove_working_dir(&self, path: &str) {
        self.inner.remove_working_dir(path);
    }

    fn working_dirs(&self) -> Vec<String> {
        self.inner.working_dirs()
    }

    fn reading_dirs(&self) -> Vec<String> {
        self.inner.reading_dirs()
    }

    fn writing_dirs(&self) -> Vec<String> {
        self.inner.writing_dirs()
    }

    fn set_extra_mach_services(&self, services: &[String]) {
        self.inner.set_extra_mach_services(services);
    }

    fn clear_extra_mach_services(&self) {
        self.inner.clear_extra_mach_services();
    }

    fn grant_app_launch(&self) {
        self.inner.grant_app_launch();
    }

    fn clear_skill_grants(&self) {
        self.inner.clear_skill_grants();
    }

    fn discover_authorizable(&self) -> Vec<String> {
        self.inner.discover_authorizable()
    }
}
