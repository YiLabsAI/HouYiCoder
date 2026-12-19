//! Persisted digests of the request prefix a model call carried.
//!
//! The system prompt digest, its per-section digests in prefix order, and the
//! tool schema digest let a reopened session attribute its first cache break
//! to an upgraded prompt section or tool schema instead of an unknown cause.

use serde::{Deserialize, Serialize};

/// Prefix digests stored beside a turn's usage record.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptFingerprintFields {
    /// Digest of the whole system prompt text.
    #[serde(default)]
    pub system: u64,
    /// Section digests in system prompt prefix order.
    #[serde(default)]
    pub sections: [u64; 8],
    /// Digest of the ordered tool schema set.
    #[serde(default)]
    pub tools: u64,
}
