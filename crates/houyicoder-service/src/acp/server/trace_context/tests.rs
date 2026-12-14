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
    let trace = TurnTrace::from_meta(Some(&inbound()));
    let parent = trace.trace_parent();
    assert_eq!(parent.to_string(), VALID);
}

#[test]
fn test_from_meta_builds_root() {
    let trace = TurnTrace::from_meta(None);
    assert!(trace.trace_parent().sampled());
    assert_ne!(trace.trace_parent().trace_id(), [0u8; 16]);
}

#[test]
fn test_bad_value_builds_root() {
    let mut meta = Meta::new();
    meta.insert("traceparent".to_string(), Value::String("nope".into()));
    let trace = TurnTrace::from_meta(Some(&meta));
    // A bad value falls back to a root, which is a valid context of its own.
    assert_ne!(trace.trace_parent().trace_id(), [0u8; 16]);
}

#[test]
fn test_roots_differ() {
    let first = TurnTrace::root();
    let second = TurnTrace::root();
    assert_ne!(
        first.trace_parent().trace_id(),
        second.trace_parent().trace_id()
    );
}

#[test]
fn test_child_preserves_trace() {
    let trace = TurnTrace::from_meta(Some(&inbound()));
    let parent = trace.trace_parent();
    let child = trace.child(42).expect("a seed derives a span");
    assert_eq!(child.trace_parent().trace_id(), parent.trace_id());
    assert_ne!(child.trace_parent().parent_id(), parent.parent_id());
}

#[test]
fn test_child_is_deterministic() {
    let trace = TurnTrace::from_meta(Some(&inbound()));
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
    let trace = TurnTrace::from_meta(Some(&inbound()));
    assert_eq!(trace.context().trace_parent(), trace.trace_parent());
    drop(trace.span());
}
