//! The child stream forwarder's mapping of response events onto the bus.

use std::sync::Arc;
use std::time::Duration;

use houyicoder_async::bus::MessageBus;
use houyicoder_core::agent::multi_agent::bus_types::global_child_update_topic;
use houyicoder_protocol::frontend::session_update::SessionUpdate;
use tokio::time::timeout;

use super::{AgentBus, BusMessage, ChildStreamForwarder, ResponseStreamEvent};

/// A text delta becomes the child's assistant message chunk, keyed by the
/// child session.
#[tokio::test]
async fn test_forward_publishes_text() {
    let bus = Arc::new(AgentBus::new());
    let mut receiver = bus.subscribe(global_child_update_topic());
    let forwarder = ChildStreamForwarder::new(Arc::clone(&bus));
    forwarder.forward(
        "s1",
        &ResponseStreamEvent::AssistantTextDelta {
            text: "hello".to_string(),
        },
    );
    let message = timeout(Duration::from_secs(1), receiver.recv())
        .await
        .expect("a publish lands")
        .expect("the bus is open");
    let BusMessage::ChildUpdate { child_id, update } = message else {
        panic!("expected a child update");
    };
    assert_eq!(child_id, "s1");
    let SessionUpdate::AgentMessageChunk(chunk) = *update else {
        panic!("expected a text chunk");
    };
    assert!(format!("{:?}", chunk.content).contains("hello"));
}

/// A tool argument delta has no standalone update, so nothing is published
/// for it and the durable session log stays the only place that records it.
#[tokio::test]
async fn test_forward_skips_tool_input() {
    let bus = Arc::new(AgentBus::new());
    let mut receiver = bus.subscribe(global_child_update_topic());
    let forwarder = ChildStreamForwarder::new(Arc::clone(&bus));
    forwarder.forward(
        "s1",
        &ResponseStreamEvent::ToolInputDelta {
            text: "{\"q\":".to_string(),
        },
    );
    let result = timeout(Duration::from_millis(50), receiver.recv()).await;
    assert!(result.is_err(), "no update is published for a tool delta");
}
