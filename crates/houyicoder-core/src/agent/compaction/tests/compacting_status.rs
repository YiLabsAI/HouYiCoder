//! Tests for the automatic compaction status span.

use std::sync::{Arc, Mutex};

use houyicoder_api::agent_event::{AgentEventHandlers, CompactingEvent};

use super::super::CompactingGuard;

#[test]
fn test_compacting_guard_reports_ends() {
    let seen: Arc<Mutex<Vec<CompactingEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let mut handlers = AgentEventHandlers::default();
    handlers.set_compacting(Arc::new(move |event| {
        captured.lock().expect("status lock").push(event);
    }));

    {
        let _guard = CompactingGuard::begin(handlers.clone(), 254_900);
        // The start is emitted by begin, before any summary runs.
        assert_eq!(seen.lock().expect("status lock").len(), 1);
    }

    // Leaving scope dropped the guard, closing the span even though no return
    // or error path ran its own cleanup.
    let events = seen.lock().expect("status lock");
    assert_eq!(events.len(), 2);
    assert!(events[0].active);
    assert_eq!(events[0].pre_tokens, 254_900);
    assert!(!events[1].active);
}
