//! Serialized access to the process-wide unfenced flag in unit tests.

use std::sync::{Mutex, MutexGuard};

use houyicoder_sandbox::{is_unfenced, set_unfenced};

static UNFENCED_LOCK: Mutex<()> = Mutex::new(());

/// Holds the shared unfenced lock and restores the flag's previous value on
/// drop, so tests that read or change the flag never overlap.
pub(crate) struct UnfencedGuard {
    previous: bool,
    _lock: MutexGuard<'static, ()>,
}

impl UnfencedGuard {
    /// Take the shared lock without changing the flag.
    pub(crate) fn hold() -> Self {
        let lock = UNFENCED_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            previous: is_unfenced(),
            _lock: lock,
        }
    }

    /// Take the shared lock, set the flag, and restore its previous value on
    /// drop.
    pub(crate) fn set(value: bool) -> Self {
        let guard = Self::hold();
        set_unfenced(value);
        guard
    }
}

impl Drop for UnfencedGuard {
    fn drop(&mut self) {
        set_unfenced(self.previous);
    }
}
