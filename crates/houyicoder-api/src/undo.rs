//! Workspace undo history and default snapshot retention window.

/// Default snapshot retention: seven days. Snapshots older than this are
/// pruned at the start of each run. Overridable via the runner.
pub const DEFAULT_SNAPSHOT_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// The outcome of a restore attempt: empty, restored, or failed, kept apart
/// so a failure is never read as an empty stack.
#[derive(Debug)]
pub enum UndoOutcome {
    /// The undo stack is empty, nothing to undo.
    Empty,
    /// Restore succeeded and the string describes what was undone.
    Restored(String),
    /// Restore failed and the entry stays on the stack so the user can retry.
    Failed(String),
}

/// Recovery history for destructive workspace operations. The composition
/// root installs it on the runner; the same undo stack is shared with the
/// shell tool so push and pop observe one history.
pub trait UndoHistory: Send + Sync {
    /// Restore the newest entry, removing it only when the restore succeeds.
    fn undo_last(&self) -> UndoOutcome;
    /// Drop expired snapshots and enforce the store size cap.
    fn prune(&self, ttl_secs: u64, size_cap_bytes: u64);
    /// Schedule the same retention pass on the blocking pool.
    fn spawn_prune(&self, ttl_secs: u64, size_cap_bytes: u64);
    /// Number of operations currently available to undo.
    fn depth(&self) -> usize;
}
