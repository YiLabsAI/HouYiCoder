//! Bounded accumulation and finalization of streamed tool-call fragments.

use super::{MAX_TOOL_ARGS_BYTES, MAX_TOOL_CALL_SLOTS, unique_id_gen};
use houyicoder_protocol::llm::{LlmEvent, ProviderError};
use serde_json::Value;

#[cfg(test)]
mod tests;

/// Accumulator for one streamed tool call. OpenAI streams a tool call across
/// many chunks keyed by index. The first chunk carries id and function.name,
/// the following chunks concatenate function.arguments fragments. We reassemble
/// at finish so the loop can dispatch the call, the input is not shown live as
/// it streams, only the reassembled call is.
#[derive(Default)]
pub(crate) struct ToolCallAccum {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) args: String,
}

/// Merge one streamed tool-call fragment, a delta.tool_calls[i] JSON object,
/// into the by-index accumulator, returning the slot it merged into so a caller
/// that publishes per-fragment events reads the same slot this merge used
/// rather than parsing the index a second time. The first chunk carries id and
/// function.name, arguments arrive as concatenated string fragments. Pure, no
/// I/O, so the reassembly is unit-testable without a mock SSE server.
pub(crate) fn accumulate_tool_call(
    acc: &mut Vec<ToolCallAccum>,
    tc: &Value,
) -> Result<usize, ProviderError> {
    let raw_idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
    let needed = usize::try_from(raw_idx)
        .ok()
        .and_then(|idx| idx.checked_add(1))
        .filter(|&slots| slots <= MAX_TOOL_CALL_SLOTS)
        .ok_or_else(|| {
            ProviderError::StreamProtocol(format!(
                "tool call index {raw_idx} exceeds the {MAX_TOOL_CALL_SLOTS} slot limit"
            ))
        })?;
    let idx = needed - 1;
    if idx >= acc.len() {
        acc.resize_with(needed, ToolCallAccum::default);
    }
    let slot = &mut acc[idx];
    if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
        slot.id = id.into();
    }
    if let Some(f) = tc.get("function") {
        if let Some(name) = f.get("name").and_then(|v| v.as_str()) {
            slot.name = name.into();
        }
        if let Some(args) = f.get("arguments").and_then(|v| v.as_str()) {
            let next_len = slot.args.len().checked_add(args.len()).ok_or_else(|| {
                ProviderError::StreamProtocol("tool call arguments overflowed".into())
            })?;
            if next_len > MAX_TOOL_ARGS_BYTES {
                return Err(ProviderError::StreamProtocol(format!(
                    "tool call arguments exceeded the {MAX_TOOL_ARGS_BYTES} byte limit"
                )));
            }
            slot.args.push_str(args);
        }
    }
    Ok(idx)
}

/// Reassemble accumulated tool-call fragments into LlmEvent events for the
/// loop to dispatch. Entries with no name are dropped, a fragment that never
/// received its first chunk. Arguments that fail to parse as JSON become a
/// MalformedToolCall carrying the raw text and parser error, never a forged
/// empty object, so a tool without required arguments cannot run silently.
/// Id uniqueness is delegated to unique_id_gen, whose doc states the
/// invariant and the consumers that depend on it.
pub(crate) fn finalize_tool_calls(acc: Vec<ToolCallAccum>) -> Vec<LlmEvent> {
    let mut unique_id = unique_id_gen();
    acc.into_iter()
        .filter(|tc| !tc.name.is_empty())
        .map(|tc| {
            let id = unique_id(&tc.id);
            match serde_json::from_str(&tc.args) {
                Ok(input) => LlmEvent::ToolCall {
                    id,
                    name: tc.name,
                    input,
                },
                Err(error) => {
                    tracing::debug!(tool = %tc.name, call_id = %id, %error, "tool arguments did not parse");
                    LlmEvent::MalformedToolCall {
                        id,
                        name: tc.name,
                        raw_arguments: tc.args,
                        error: error.to_string(),
                    }
                }
            }
        })
        .collect()
}
