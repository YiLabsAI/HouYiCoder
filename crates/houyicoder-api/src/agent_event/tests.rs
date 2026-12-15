//! Tests for this module.

use super::*;
use std::sync::Mutex;

#[test]
fn test_handlers_isolate_event_domains() {
    let responses = Arc::new(Mutex::new(Vec::new()));
    let notices = Arc::new(Mutex::new(Vec::new()));
    let mut handlers = AgentEventHandlers::default();
    let captured = Arc::clone(&responses);
    handlers.set_response_stream(Arc::new(move |event| {
        captured.lock().expect("response lock").push(event);
    }));
    let captured = Arc::clone(&notices);
    handlers.set_user_notice(Arc::new(move |event| {
        captured.lock().expect("notice lock").push(event);
    }));

    handlers.emit_response_stream(ResponseStreamEvent::AssistantTextDelta {
        text: "answer".into(),
    });

    assert_eq!(responses.lock().expect("response lock").len(), 1);
    assert!(notices.lock().expect("notice lock").is_empty());
}

#[test]
fn test_compacting_reaches_handler() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut handlers = AgentEventHandlers::default();
    let captured = Arc::clone(&seen);
    handlers.set_compacting(Arc::new(move |event| {
        captured.lock().expect("compaction lock").push(event);
    }));

    handlers.emit_compacting(CompactingEvent {
        active: true,
        pre_tokens: 254_900,
    });

    let events = seen.lock().expect("compaction lock");
    assert_eq!(events.len(), 1);
    assert!(events[0].active);
    assert_eq!(events[0].pre_tokens, 254_900);
}
