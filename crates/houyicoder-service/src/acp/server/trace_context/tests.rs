//! Tests for the turn-scoped trace context binding.

use houyicoder_protocol::acp_wire::Meta;
use serde_json::Value;

use super::TurnTrace;

const VALID: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

fn inbound() -> Meta {
    let mut meta = Meta::new();
    meta.insert("traceparent".to_string(), Value::String(VALID.into()));
    meta
}

#[test]
fn test_from_meta_keeps_trace() {
    let trace = TurnTrace::from_meta(Some(&inbound())).expect("a valid header binds");
    assert_eq!(trace.trace_parent().to_string(), VALID);
}

#[test]
fn test_absent_meta_is_none() {
    assert!(TurnTrace::from_meta(None).is_none());
    assert!(TurnTrace::from_meta(Some(&Meta::new())).is_none());
}

#[test]
fn test_bad_meta_is_none() {
    let mut meta = Meta::new();
    meta.insert("traceparent".to_string(), Value::String("nope".into()));
    assert!(TurnTrace::from_meta(Some(&meta)).is_none());
}

#[test]
fn test_child_preserves_trace() {
    let trace = TurnTrace::from_meta(Some(&inbound())).expect("valid header");
    let parent = trace.trace_parent();
    let child = trace.child(42).expect("a seed derives a span");
    assert_eq!(child.trace_parent().trace_id(), parent.trace_id());
    assert_ne!(child.trace_parent().parent_id(), parent.parent_id());
}

#[test]
fn test_child_is_deterministic() {
    let trace = TurnTrace::from_meta(Some(&inbound())).expect("valid header");
    let first = trace.child(7).expect("seed seven derives");
    let second = trace.child(7).expect("seed seven derives again");
    assert_eq!(first, second);
    let other = trace.child(8).expect("seed eight derives");
    assert_ne!(
        first.trace_parent().parent_id(),
        other.trace_parent().parent_id()
    );
}

#[test]
fn test_context_accessors() {
    let trace = TurnTrace::from_meta(Some(&inbound())).expect("valid header");
    assert_eq!(trace.context().trace_parent(), trace.trace_parent());
    drop(trace.span());
}
