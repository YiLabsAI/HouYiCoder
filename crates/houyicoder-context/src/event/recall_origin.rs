//! Why a memory recall event was written.

use serde::{Deserialize, Serialize};

/// Which recall path wrote a memory recall event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryRecallOrigin {
    /// The per-turn memory selection for the user's request.
    #[serde(rename = "turn")]
    Turn,
    /// A lesson selected in response to a tool failure.
    #[serde(rename = "failure")]
    Failure,
}
