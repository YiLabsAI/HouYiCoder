//! Constructors that centralize a record's field set.

use serde_json::Value;

use super::SessionEvent;

impl SessionEvent {
    /// Build a ToolResult with zero duration (the host did not time the call).
    /// Centralizes the field set so adding fields does not churn every call
    /// site; the agent loop passes a real duration_ms when timing wires.
    pub fn tool_result(call_id: impl Into<String>, output: Value) -> Self {
        Self::ToolResult {
            call_id: call_id.into(),
            output,
            duration_ms: 0,
            started_at_ms: None,
            diff: None,
        }
    }

    /// Whether this record states where the session came from rather than any
    /// work a turn did. It is written before the session's first prompt and
    /// belongs to no turn, so every fold that numbers turns passes over it.
    pub fn is_lineage_record(&self) -> bool {
        matches!(self, Self::ChildDelegated { .. })
    }
}
