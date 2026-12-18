//! Read-only assembly for the shared-prefix summary path.

use houyicoder_context::{CheckpointManifest, ContextBackend, SessionLogEntry};

use super::{AssembledContext, AssemblyInput, AssemblyMode, ContextBuilder, ConversationCost};

impl ContextBuilder {
    /// Assemble the same prompt and history the next turn sends without
    /// recording retention decisions, reporting materialized sizes, writing
    /// the per-turn budget, consuming a pending recompute, or replacing the
    /// turn measurement.
    pub(crate) fn build_for_summary(
        &self,
        events: &[SessionLogEntry],
        manifest: Option<&CheckpointManifest>,
        backend: Option<&dyn ContextBackend>,
        input: &AssemblyInput<'_>,
    ) -> AssembledContext {
        self.assemble(
            events,
            manifest,
            backend,
            input,
            ConversationCost::SectionsOnly,
            AssemblyMode {
                mutating: false,
                continuation: true,
            },
        )
    }
}

#[cfg(test)]
mod tests;
