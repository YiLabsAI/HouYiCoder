//! Translates multi-agent status changes into sequenced frontend events.

use std::collections::HashMap;
use std::sync::Arc;

use houyicoder_async::bus::MessageBus;
use houyicoder_core::agent::multi_agent::bus_types::{
    AgentBus, BusMessage, ChildRunMode, global_completed_topic, global_progress_topic,
    spawned_topic,
};
use houyicoder_protocol::frontend::completion::CompletionStatus;
use houyicoder_protocol::frontend::event::FrontendEvent;

use crate::server::EventSequencer;
use tokio::runtime::Handle;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;

/// Subscribe to fleet status changes and submit reliable status events.
/// Returns the task handle for the host lifecycle owner to reap; the cancel
/// token ends the loop at shutdown so the relay does not outlive its bus.
pub fn spawn(
    bus: Option<Arc<AgentBus>>,
    event_sequencer: EventSequencer,
    runtime: Handle,
    cancel: houyicoder_async::CancellationToken,
) -> Option<JoinHandle<()>> {
    let bus = bus?;
    let mut spawned_rx = bus.subscribe(spawned_topic());
    let mut progress_rx = bus.subscribe(global_progress_topic());
    let mut completed_rx = bus.subscribe(global_completed_topic());
    let handle = runtime.spawn(async move {
        let mut children: HashMap<String, (String, Snapshot)> = HashMap::new();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                msg = spawned_rx.recv() => match msg {
                    Ok(BusMessage::Spawned { child }) => {
                        let snap = Snapshot {
                            description: child.description.clone(),
                            backend: child.backend.clone(),
                            foreground: child.run_mode == ChildRunMode::Foreground,
                            ..Snapshot::default()
                        };
                        emit(&event_sequencer, &child.agent_id, &child.agent_type, &snap);
                        children.insert(child.agent_id, (child.agent_type, snap));
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                },
                msg = progress_rx.recv() => match msg {
                    Ok(BusMessage::Progress { child, turn, tokens, tool_uses, last_activity }) => {
                        // A later progress message may arrive without the
                        // descriptor's description (a re-registered child, a
                        // relay that joined late), so the summary already held
                        // survives instead of being blanked mid-run.
                        let known = children
                            .get(&child.agent_id)
                            .map(|(_, snap)| snap.description.clone())
                            .unwrap_or_else(|| child.description.clone());
                        let entry = children
                            .entry(child.agent_id.clone())
                            .or_insert_with(|| (child.agent_type.clone(), Snapshot::default()));
                        entry.1 = Snapshot {
                            description: if child.description.is_empty() { known } else { child.description.clone() },
                            backend: child.backend.clone(),
                            foreground: child.run_mode == ChildRunMode::Foreground,
                            turn,
                            tokens,
                            tool_uses,
                            last_activity,
                            completed: None,
                        };
                        emit(&event_sequencer, &child.agent_id, &entry.0, &entry.1);
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                },
                msg = completed_rx.recv() => match msg {
                    Ok(BusMessage::Completed { child, status, summary }) => {
                        let mut snap = children
                            .remove(&child.agent_id)
                            .map_or_else(Snapshot::default, |(_, snap)| snap);
                        snap.backend = child.backend.clone();
                        snap.foreground = child.run_mode == ChildRunMode::Foreground;
                        snap.completed = Some(status);
                        snap.last_activity = Some(summary);
                        emit(&event_sequencer, &child.agent_id, &child.agent_type, &snap);
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                },
            }
        }
    });
    Some(handle)
}

#[derive(Default)]
struct Snapshot {
    /// The delegating call's task summary, held across progress messages so a
    /// message that omits it does not blank the fleet row's only label.
    description: String,
    turn: u32,
    tokens: u64,
    tool_uses: u32,
    last_activity: Option<String>,
    completed: Option<CompletionStatus>,
    /// The external program the child runs behind, carried so the badge
    /// survives every snapshot of the row.
    backend: Option<String>,
    /// Whether a caller still waits on this child inline. A hand-over flips
    /// the child's run mode, so the next status of any kind carries the new
    /// answer and the client's key hint follows within a turn boundary.
    foreground: bool,
}

fn emit(event_sequencer: &EventSequencer, agent_id: &str, subagent_type: &str, snap: &Snapshot) {
    event_sequencer.enqueue_reliable(FrontendEvent::AgentStatus {
        agent_id: agent_id.to_string(),
        subagent_type: subagent_type.to_string(),
        description: snap.description.clone(),
        backend: snap.backend.clone(),
        turn: snap.turn,
        tokens: snap.tokens,
        tool_uses: snap.tool_uses,
        last_activity: snap.last_activity.clone(),
        completed: snap.completed.clone(),
        foreground: snap.foreground,
    });
}

#[cfg(test)]
mod tests;
