//! Unit tests for streamed tool-call accumulation and finalization.

use super::*;
use crate::openai_compat::{MAX_TOOL_ARGS_BYTES, MAX_TOOL_CALL_SLOTS};
use houyicoder_protocol::llm::{LlmEvent, ProviderError};
use serde_json::json;

#[test]
fn test_accumulate_and_finalize_tool() {
    // OpenAI streams a tool call across chunks: first carries id + name,
    // following chunks concatenate arguments fragments. Reassembly must
    // yield one ToolCall with the parsed arguments.
    let mut acc: Vec<ToolCallAccum> = Vec::new();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 0, "id": "call_1", "function": {"name": "bash", "arguments": "{\"comm"}}),
    )
    .unwrap();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 0, "function": {"arguments": "and\":\"ls\"}"}}),
    )
    .unwrap();
    let events = finalize_tool_calls(acc);
    assert_eq!(events.len(), 1);
    match &events[0] {
        LlmEvent::ToolCall { id, name, input } => {
            assert_eq!(id, "call_1");
            assert_eq!(name, "bash");
            assert_eq!(input["command"], "ls");
        }
        _ => panic!("expected ToolCall"),
    }
}

#[test]
fn test_finalize_orders_calls() {
    // Two tool calls interleaved by index reassemble to two events, in
    // index order, each with its own id/name/args.
    let mut acc: Vec<ToolCallAccum> = Vec::new();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 1, "id": "b", "function": {"name": "edit", "arguments": "{\"p\":"}}),
    )
    .unwrap();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 0, "id": "a", "function": {"name": "bash", "arguments": "{\"c\":"}}),
    )
    .unwrap();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 0, "function": {"arguments": "\"ls\"}"}}),
    )
    .unwrap();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 1, "function": {"arguments": "1}"}}),
    )
    .unwrap();
    let events = finalize_tool_calls(acc);
    assert_eq!(events.len(), 2);
    assert!(matches!(&events[0], LlmEvent::ToolCall { name, .. } if name == "bash"));
    assert!(matches!(&events[1], LlmEvent::ToolCall { name, .. } if name == "edit"));
}

#[test]
fn test_finalize_malformed_args_fallback() {
    // Incomplete arguments (stream cut mid-fragment) must not panic; they
    // fall back to an empty object so the loop gets a ToolCall, not a crash.
    let mut acc: Vec<ToolCallAccum> = Vec::new();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 0, "id": "x", "function": {"name": "bash", "arguments": "{\"comm"}}),
    )
    .unwrap();
    let events = finalize_tool_calls(acc);
    assert_eq!(events.len(), 1);
    match &events[0] {
        LlmEvent::ToolCall { name, input, .. } => {
            assert_eq!(name, "bash");
            assert!(input.is_object());
            assert!(input.as_object().unwrap().is_empty());
        }
        _ => panic!("expected ToolCall"),
    }
}

#[test]
fn test_finalize_mints_empty_id() {
    // Some OpenAI-compatible endpoints omit the id field on streamed tool_call
    // deltas. Without a minted id, every call shares an empty id and the
    // transcript's FIFO pairing crosses results across calls (a Read result
    // landing under an Edit chip). An empty id must be replaced with a unique
    // non-empty one; two empty-id calls get distinct ids.
    let mut acc: Vec<ToolCallAccum> = Vec::new();
    accumulate_tool_call(
        &mut acc,
        // No id field in the delta.
        &json!({"index": 0, "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}}),
    )
    .unwrap();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 1, "function": {"name": "edit", "arguments": "{\"path\":\"a\"}"}}),
    )
    .unwrap();
    let events = finalize_tool_calls(acc);
    assert_eq!(events.len(), 2);
    let ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    assert!(ids.iter().all(|id| !id.is_empty()), "no empty id: {ids:?}");
    assert!(ids[0] != ids[1], "distinct minted ids: {ids:?}");
    assert!(ids[0].starts_with("houyi_tc_"), "minted prefix: {ids:?}");
}

#[test]
fn test_finalize_mints_duplicate_id() {
    // Two tool calls in one streamed response that share a genuine non-empty
    // id (a provider reusing one id across calls) must not both ship with the
    // same id: the second is minted so transcript pairing stays unambiguous.
    let mut acc: Vec<ToolCallAccum> = Vec::new();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 0, "id": "dup", "function": {"name": "read", "arguments": "{\"path\":\"a\"}"}}),
    )
    .unwrap();
    accumulate_tool_call(
        &mut acc,
        &json!({"index": 1, "id": "dup", "function": {"name": "edit", "arguments": "{\"path\":\"a\"}"}}),
    )
    .unwrap();
    let events = finalize_tool_calls(acc);
    assert_eq!(events.len(), 2);
    let ids: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            LlmEvent::ToolCall { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids[0], "dup", "first call keeps its id: {ids:?}");
    assert!(ids[1].starts_with("houyi_tc_"), "duplicate minted: {ids:?}");
    assert_ne!(ids[0], ids[1], "distinct: {ids:?}");
}

#[test]
fn test_tool_slot_reject() {
    let mut acc = Vec::new();
    assert!(
        accumulate_tool_call(&mut acc, &json!({"index": u64::MAX})).is_err(),
        "u64 max must not wrap or allocate"
    );
    assert!(acc.is_empty());
    assert!(
        accumulate_tool_call(&mut acc, &json!({"index": 100_000_000u64})).is_err(),
        "a sparse index must fail before resizing"
    );
    assert!(acc.is_empty());
}

#[test]
fn test_slot_index_bounds() {
    let mut acc = Vec::new();
    let last = MAX_TOOL_CALL_SLOTS - 1;
    assert_eq!(
        accumulate_tool_call(&mut acc, &json!({"index": last})).unwrap(),
        last
    );
    assert_eq!(acc.len(), MAX_TOOL_CALL_SLOTS);
    let err = accumulate_tool_call(&mut acc, &json!({"index": MAX_TOOL_CALL_SLOTS})).unwrap_err();
    assert!(matches!(err, ProviderError::StreamProtocol(_)));
}

#[test]
fn test_tool_args_byte_limit() {
    let mut acc = Vec::new();
    let oversized = "x".repeat(MAX_TOOL_ARGS_BYTES + 1);
    let err = accumulate_tool_call(
        &mut acc,
        &json!({
            "index": 0,
            "id": "a",
            "function": {"name": "read", "arguments": oversized}
        }),
    )
    .unwrap_err();
    assert!(matches!(err, ProviderError::StreamProtocol(_)));
}

#[test]
fn test_args_exact_bound() {
    let mut acc = Vec::new();
    let exact = "x".repeat(MAX_TOOL_ARGS_BYTES);
    accumulate_tool_call(
        &mut acc,
        &json!({
            "index": 0,
            "id": "a",
            "function": {"name": "read", "arguments": exact}
        }),
    )
    .unwrap();
    let err = accumulate_tool_call(
        &mut acc,
        &json!({"index": 0, "function": {"arguments": "x"}}),
    )
    .unwrap_err();
    assert!(matches!(err, ProviderError::StreamProtocol(_)));
}
