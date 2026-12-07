//! Sidecar-backed provider stub. The real backend is not connected yet; the
//! rank default returns no candidates and put succeeds as a no-op until
//! that contract is implemented.

use houyicoder_api::memory::{MemoryProvider, MemoryWriteOutcome};
use houyicoder_context::{MemoryEntry, MemoryError, MemoryScope};

/// A placeholder rank provider for a backend not yet connected.
pub struct StubMemoryProvider;

impl StubMemoryProvider {
    pub fn new() -> Self {
        Self
    }
}

impl Default for StubMemoryProvider {
    fn default() -> Self {
        Self
    }
}

impl MemoryProvider for StubMemoryProvider {
    fn write_in_scope(
        &self,
        _entry: MemoryEntry,
        _scope: MemoryScope,
        _session_id: Option<&str>,
    ) -> Result<MemoryWriteOutcome, MemoryError> {
        Ok(MemoryWriteOutcome::Created)
    }
}

#[cfg(test)]
mod tests;
