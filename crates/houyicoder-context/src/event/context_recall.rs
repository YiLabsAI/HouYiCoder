//! The logged shape of a conversation search recall.

use serde::{Deserialize, Serialize};

/// Which conversation search mode produced a recall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextRecallMode {
    /// Keyword search over the transcript.
    Query,
    /// A range listing of turn rows.
    Turns,
    /// A read of stored tool output.
    Stored,
    /// A mode a newer build wrote, so a newer log still reads instead of
    /// failing the line.
    #[serde(other)]
    Unknown,
}
