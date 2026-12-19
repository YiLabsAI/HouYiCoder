//! Prefix-change attribution for the historical-reasoning ceiling.
//!
//! The strip changes the prefix bytes once, on the assembly that first crosses
//! the ceiling. Later assemblies over the same events strip the same bytes and
//! leave the prefix unchanged until a clear or compaction resets the marker.

use super::CachedPrefixState;

impl CachedPrefixState {
    /// Mark that this assembly's historical-reasoning ceiling changed the
    /// prefix bytes on purpose. The one response after the transition is
    /// exempted from the collapse verdict and attributed to the strip; later
    /// assemblies over the same ceiling keep the stripped bytes unchanged and
    /// do not mark the prefix again.
    pub fn mark_reasoning_stripped(&self) {
        if let Ok(mut state) = self.state.lock() {
            if state.reasoning_strip_seen {
                return;
            }
            state.reasoning_strip_seen = true;
            state.prefix_changed = true;
            state.reasoning_stripped = true;
        }
    }

    /// Whether the last turn assembly stripped historical reasoning. The
    /// break detector reads this once, before the cache state advances.
    pub fn reasoning_stripped(&self) -> bool {
        self.state
            .lock()
            .map(|state| state.reasoning_stripped)
            .unwrap_or(false)
    }

    /// Clear the strip marker after the response that observed it.
    pub fn clear_reasoning_stripped(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.reasoning_stripped = false;
        }
    }
}
