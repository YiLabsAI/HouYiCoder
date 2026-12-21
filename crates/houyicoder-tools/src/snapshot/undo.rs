//! Shared undo history and snapshot store exposed through the undo port.

use std::sync::Arc;
use std::sync::Mutex;

use houyicoder_api::undo::UndoHistoryPort;
use houyicoder_api::undo::UndoOutcome;
use tokio::task::spawn_blocking;

use super::SnapshotStore;
use super::UndoStack;

/// The undo stack and snapshot store the runner and shell tool share.
pub struct UndoHistory {
    stack: Arc<Mutex<UndoStack>>,
    store: Arc<SnapshotStore>,
}

impl UndoHistory {
    /// Pair the undo stack with the snapshot store that restores its entries.
    pub fn new(stack: Arc<Mutex<UndoStack>>, store: Arc<SnapshotStore>) -> Self {
        Self { stack, store }
    }
}

impl UndoHistoryPort for UndoHistory {
    fn undo_last(&self) -> UndoOutcome {
        let Ok(mut guard) = self.stack.lock() else {
            return UndoOutcome::Empty;
        };
        let Some(entry) = guard.peek() else {
            return UndoOutcome::Empty;
        };
        match self.store.restore(entry) {
            Ok(()) => {
                let entry = guard.pop().expect("peeked entry exists after restore");
                UndoOutcome::Restored(entry.description())
            }
            Err(e) => UndoOutcome::Failed(e.to_string()),
        }
    }

    fn prune(&self, ttl_secs: u64, size_cap_bytes: u64) {
        let protected = self
            .stack
            .lock()
            .ok()
            .map(|s| s.snapshot_paths())
            .unwrap_or_default();
        self.store.prune(ttl_secs, size_cap_bytes, &protected);
    }

    fn spawn_prune(&self, ttl_secs: u64, size_cap_bytes: u64) {
        if !self.store.try_acquire_prune() {
            return;
        }
        let protected = self
            .stack
            .lock()
            .ok()
            .map(|s| s.snapshot_paths())
            .unwrap_or_default();
        let store = Arc::clone(&self.store);
        struct FinishGuard(Arc<SnapshotStore>);
        impl Drop for FinishGuard {
            fn drop(&mut self) {
                self.0.finish_prune();
            }
        }
        drop(spawn_blocking(move || {
            let _guard = FinishGuard(Arc::clone(&store));
            store.prune(ttl_secs, size_cap_bytes, &protected);
        }));
    }

    fn depth(&self) -> usize {
        self.stack.lock().ok().map(|s| s.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests;
