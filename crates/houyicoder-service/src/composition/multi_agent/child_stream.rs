//! Forwards a child runner's live text and reasoning onto the bus under the
//! child's id, so a host that renders child threads receives its stream.
//!
//! Only the child's runner produces those deltas, so the forwarder installs
//! a handler on the child before its first turn. Tool progress is not
//! forwarded: a call's start and result travel as durable session events on
//! the parent path, so a lone progress update would name a call the client
//! never opened. A client reads a child's tool detail by loading its session.

use std::sync::Arc;

use houyicoder_api::agent_event::ResponseStreamEvent;
use houyicoder_async::bus::MessageBus;
use houyicoder_context::SessionId;
use houyicoder_core::agent::Runner;
use houyicoder_core::agent::multi_agent::ChildEventForwarder;
use houyicoder_core::agent::multi_agent::bus_types::{
    AgentBus, BusMessage, global_child_update_topic,
};

use crate::protocol_adapter::map_stream_event;

/// The host's child event forwarder, publishing every child's live stream
/// under the child's own id.
pub(in crate::composition) struct ChildStreamForwarder {
    bus: Arc<AgentBus>,
}

impl ChildStreamForwarder {
    /// Build the forwarder over the bus the spawn path already carries.
    pub(in crate::composition) fn new(bus: Arc<AgentBus>) -> Self {
        Self { bus }
    }

    /// Publish one response-stream event as the child's own update. A
    /// translation that yields no update costs one match only.
    pub(in crate::composition) fn forward(&self, child: &str, event: &ResponseStreamEvent) {
        if let Some(update) = map_stream_event(event) {
            self.bus.publish(
                global_child_update_topic(),
                BusMessage::ChildUpdate {
                    child_id: child.to_string(),
                    update: Box::new(update),
                },
            );
        }
    }
}

impl ChildEventForwarder for ChildStreamForwarder {
    fn attach(&self, runner: &mut Runner, child: SessionId) {
        let bus = Arc::clone(&self.bus);
        let child = child.to_string();
        let mut handlers = runner.event_handlers();
        handlers.set_response_stream(Arc::new(move |event: ResponseStreamEvent| {
            ChildStreamForwarder {
                bus: Arc::clone(&bus),
            }
            .forward(&child, &event);
        }));
        runner.set_event_handlers(handlers);
    }
}

#[cfg(test)]
mod tests;
