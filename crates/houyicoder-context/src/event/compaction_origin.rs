//! Which path requested a compaction pass.

use serde::{Deserialize, Serialize};

/// Which path wrote a compaction boundary event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionOrigin {
    /// A manual compaction requested by the user.
    Manual,
    /// An automatic compaction running inside a model turn.
    Turn,
    /// An automatic compaction running between turns while the session is idle.
    Idle,
}
