//! Per-child non-blocking locks deciding which writer records the delegation
//! return event.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};

/// Non-blocking lock set keyed by child session id, ensuring at most one task
/// writes a child's return record.
///
/// A live child completion and the orphan-reconciliation scan can both reach
/// the same child, and only one of them may append its return; acquiring the
/// lock decides the winner before either appends. Shared via Arc because the
/// scan runs on the parent's turn while live completion runs on the child's
/// task.
#[derive(Clone, Default)]
pub(super) struct ReturnWriteLocks {
    locked: Arc<Mutex<HashSet<String>>>,
}

impl ReturnWriteLocks {
    /// Try to acquire exclusive write ownership of this child's return record.
    ///
    /// Returns None when another writer already holds the lock for this child.
    /// The returned guard releases the lock on drop, so a writer cancelled
    /// mid-operation never leaves a permanently wedged child entry.
    pub(super) fn try_lock(&self, child: &str) -> Option<ReturnWriteGuard<'_>> {
        let mut locked = self.locked_set();
        locked.insert(child.to_string()).then(|| ReturnWriteGuard {
            locks: self,
            child: child.to_string(),
        })
    }

    /// Recover the inner set even if a prior writer panicked while holding the
    /// mutex, so one panic does not block return writes for every child.
    fn locked_set(&self) -> MutexGuard<'_, HashSet<String>> {
        self.locked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// RAII guard releasing one child's return-write lock on drop.
pub(super) struct ReturnWriteGuard<'a> {
    locks: &'a ReturnWriteLocks,
    child: String,
}

impl Drop for ReturnWriteGuard<'_> {
    fn drop(&mut self) {
        self.locks.locked_set().remove(&self.child);
    }
}
