//! Tests for the W3C traceparent boundary type.

use serde_json::Map;
use serde_json::Value;

use super::TraceParent;
use super::TraceParentError;
use super::W3cTraceContext;

const VALID: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

#[test]
fn test_traceparent_roundtrip() {
    let parsed = TraceParent::parse(VALID).expect("the reference header parses");
    assert!(parsed.sampled());
    assert_eq!(parsed.to_string(), VALID);
}

#[test]
fn test_traceparent_accepts_uppercase() {
    let upper = VALID.to_uppercase();
    let parsed = TraceParent::parse(&upper).expect("hex case does not matter");
    assert_eq!(parsed.to_string(), VALID);
}

#[test]
fn test_traceparent_rejects_shape() {
    assert_eq!(
        TraceParent::parse("00-abc-def"),
        Err(TraceParentError::Shape)
    );
    assert_eq!(
        TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra"),
        Err(TraceParentError::Shape)
    );
}

#[test]
fn test_traceparent_rejects_length() {
    assert_eq!(
        TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e473-00f067aa0ba902b7-01"),
        Err(TraceParentError::Length)
    );
}

#[test]
fn test_traceparent_rejects_non_hex() {
    assert_eq!(
        TraceParent::parse("00-4bf92f3577b34da6a3ce929d0e0e47zz-00f067aa0ba902b7-01"),
        Err(TraceParentError::Hex)
    );
}

#[test]
fn test_traceparent_rejects_version() {
    assert_eq!(
        TraceParent::parse("ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
        Err(TraceParentError::ReservedVersion)
    );
}

#[test]
fn test_traceparent_rejects_zero_ids() {
    let zero_trace = "00-00000000000000000000000000000000-00f067aa0ba902b7-01";
    let zero_parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01";
    assert_eq!(
        TraceParent::parse(zero_trace),
        Err(TraceParentError::ZeroId)
    );
    assert_eq!(
        TraceParent::parse(zero_parent),
        Err(TraceParentError::ZeroId)
    );
}

#[test]
fn test_traceparent_meta_roundtrip() {
    let parsed = TraceParent::parse(VALID).expect("valid");
    let mut meta = Map::new();
    parsed.insert_into(&mut meta);
    assert_eq!(TraceParent::from_meta(Some(&meta)), Some(parsed));
}

#[test]
fn test_traceparent_drops_bad_meta() {
    let mut meta = Map::new();
    meta.insert("traceparent".to_string(), Value::String("garbage".into()));
    assert_eq!(TraceParent::from_meta(Some(&meta)), None);
    assert_eq!(TraceParent::from_meta(None), None);
}

#[test]
fn test_context_carries_companions() {
    let mut meta = Map::new();
    meta.insert("traceparent".to_string(), Value::String(VALID.into()));
    meta.insert("tracestate".to_string(), Value::String("vendor=x".into()));
    meta.insert("baggage".to_string(), Value::String("k=v".into()));
    let context = W3cTraceContext::from_meta(Some(&meta)).expect("a valid context");
    assert_eq!(context.trace_state(), Some("vendor=x"));
    assert_eq!(context.baggage(), Some("k=v"));
}

#[test]
fn test_context_needs_traceparent() {
    let mut meta = Map::new();
    meta.insert("baggage".to_string(), Value::String("k=v".into()));
    assert_eq!(W3cTraceContext::from_meta(Some(&meta)), None);
}

#[test]
fn test_context_child_span() {
    let parsed = TraceParent::parse(VALID).expect("valid");
    let context = W3cTraceContext::new(parsed, Some("vendor=x".into()), None);
    let child = context
        .child_with([0x01; 8])
        .expect("a fresh span id derives");
    assert_eq!(child.trace_parent().trace_id(), parsed.trace_id());
    assert_eq!(child.trace_state(), Some("vendor=x"));
    assert_ne!(child.trace_parent().parent_id(), parsed.parent_id());
}

#[test]
fn test_context_rejects_zero_span() {
    let parsed = TraceParent::parse(VALID).expect("valid");
    let context = W3cTraceContext::new(parsed, None, None);
    assert_eq!(context.child_with([0; 8]), None);
}

#[test]
fn test_context_meta_roundtrip() {
    let parsed = TraceParent::parse(VALID).expect("valid");
    let context = W3cTraceContext::new(parsed, Some("vendor=x".into()), Some("k=v".into()));
    let mut meta = Map::new();
    context.insert_into(&mut meta);
    assert_eq!(W3cTraceContext::from_meta(Some(&meta)), Some(context));
}

#[test]
fn test_seed_child_shares_trace() {
    let parent = TraceParent::parse(VALID).expect("valid");
    let child = parent.child_from_seed(42).expect("non-zero span");
    assert_eq!(child.trace_id(), parent.trace_id());
    assert_ne!(child.parent_id(), parent.parent_id());
    let again = parent.child_from_seed(42).expect("non-zero span");
    assert_eq!(child.parent_id(), again.parent_id());
    let other = parent.child_from_seed(7).expect("non-zero span");
    assert_ne!(child.parent_id(), other.parent_id());
}
