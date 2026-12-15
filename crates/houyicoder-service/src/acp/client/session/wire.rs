//! Outbound wire helpers for an ACP child session: the trace context on a
//! request and the stop-reason labels a summary reads.

use houyicoder_protocol::frontend::run::StopReason;
use houyicoder_protocol::telemetry::{TRACEPARENT_KEY, TraceParent};
use serde_json::Map;
use serde_json::Value;

/// The params field the trace context rides in on an ACP request.
const META_KEY: &str = "_meta";

/// Attach a child traceparent to an outbound request, under the same trace id
/// the parent turn was bound to. An untraced session, or a params bag that is
/// not an object, leaves the request as is.
pub(super) fn attach_trace(trace: Option<TraceParent>, id: i64, params: &mut Value) {
    let Some(parent) = trace else {
        return;
    };
    let Some(object) = params.as_object_mut() else {
        return;
    };
    let Some(child) = parent.child_from_seed(id as u64) else {
        return;
    };
    let meta = object
        .entry(META_KEY.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(meta) = meta.as_object_mut() {
        meta.insert(
            TRACEPARENT_KEY.to_string(),
            Value::String(child.to_string()),
        );
    }
}

/// The wire stop reason as the words a reader of the summary expects.
pub(super) fn stop_reason_label(reason: StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::MaxTurnRequests => "max_turn_requests",
        StopReason::Refusal => "refusal",
        StopReason::Cancelled => "cancelled",
        _ => "unknown",
    }
}
