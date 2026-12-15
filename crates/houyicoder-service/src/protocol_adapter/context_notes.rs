//! Notices that report a context maintenance action: the boundary where a
//! compaction cut the history, with the token counts on each side, and the
//! summary text a compaction produced.

use houyicoder_context::SessionEvent;
use houyicoder_protocol::acpx::{AcpxMethod, AcpxNotification};

pub(super) fn map(kind: &SessionEvent) -> Option<AcpxNotification> {
    match kind {
        SessionEvent::CompactionBoundary {
            checkpoint,
            pre_tokens,
            post_tokens,
        } => Some(AcpxNotification::new(
            AcpxMethod::ContextCompactionBoundary,
            serde_json::json!({
                "checkpoint": checkpoint.to_string(),
                "preTokens": pre_tokens,
                "postTokens": post_tokens,
            }),
        )),
        SessionEvent::Summary { text } => Some(AcpxNotification::new(
            AcpxMethod::ContextSummary,
            serde_json::json!({ "text": text }),
        )),
        _ => None,
    }
}
