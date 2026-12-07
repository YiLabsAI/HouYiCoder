//! Whether the derived rows are behind the frame log.
//!
//! Frames and live-run updates arrive interleaved. Deriving the rows per frame
//! would recompute the same transcript many times per poll, so frame inbound
//! only marks the rows behind the log and one derivation consumes the mark
//! when the burst ends or a reader needs the rows. The flag is a cell because
//! the inbound path reaches it through a shared borrow of the transcript.

use std::cell::Cell;

/// The stale mark: set when a frame enters the log, taken by the derivation
/// that reads the log into rows.
#[derive(Debug, Default)]
pub(crate) struct StaleRows {
    stale: Cell<bool>,
}

impl StaleRows {
    /// Mark the rows behind the log. Intake sets it once per burst.
    pub(crate) fn mark(&self) {
        self.stale.set(true);
    }

    /// Whether frames entered since the rows were last derived.
    pub(crate) fn is_set(&self) -> bool {
        self.stale.get()
    }

    /// Take the mark, so the derivation that follows clears it in the same
    /// step that reads the log. Returns whether anything was pending.
    pub(crate) fn take(&self) -> bool {
        self.stale.replace(false)
    }
}
