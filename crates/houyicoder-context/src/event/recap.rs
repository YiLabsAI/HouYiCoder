//! The recap records a session log carries: what started a recap attempt and
//! what its request cost as the endpoint reported it. These are durable log
//! records, so they change with the log's compatibility contract.

use serde::{Deserialize, Serialize};

/// What started a recap attempt. The two entries differ in what cancels them:
/// the window gaining focus back cancels the away entry, while the resume
/// entry is entered by that same focus, so it runs through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecapSource {
    Away,
    Resume,
    /// A source this build does not know (written by a newer version), so a
    /// newer log still reads instead of failing the line.
    #[serde(other)]
    Unknown,
}

/// What one recap request cost, as its endpoint reported it. Every figure is
/// optional because an endpoint may omit usage; an absent one is unknown, not
/// a zero-cost call.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecapUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u64>,
    /// Wall time of the whole request, unknown when the host recorded none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}
