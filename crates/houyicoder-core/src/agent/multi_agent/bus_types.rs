//! Domain message types + topic conventions for the multi-agent bus.
//!
//! The transport (MessageBus trait + InProcBus) is generic and lives in
//! the async foundation crate; this module defines the agent-domain T
//! that plugs into it: BusMessage and the topic naming scheme.

use houyicoder_async::bus::InProcBus;
use houyicoder_protocol::frontend::completion::CompletionStatus;
use houyicoder_protocol::frontend::permission::AskReason;
use houyicoder_protocol::frontend::session_update::SessionUpdate;
use serde::{Deserialize, Serialize};

/// Whether a child blocks its parent turn or continues independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChildRunMode {
    /// The parent waits for the child result.
    Foreground,
    /// The child continues after the spawn call returns.
    Background,
}

/// Stable identity and execution mode for a child agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildDescriptor {
    /// Child session identity.
    pub agent_id: String,
    /// Registered child-agent type.
    pub agent_type: String,
    /// The task summary the delegating call carried (its description). This
    /// is what tells one child of a type from another: two explore children
    /// working on different questions are indistinguishable by type alone,
    /// and the fleet row would name neither's job. Empty when the spawn came
    /// from a source that has no model-supplied description.
    #[serde(default)]
    pub description: String,
    /// Product execution mode.
    pub run_mode: ChildRunMode,
    /// The program an external child runs behind. None for an in-process
    /// child, whose execution shares the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The parent tool call that delegated this child, when the spawn came
    /// from the agent tool. A streaming reader keys the child's live card to
    /// the call already on screen, so progress appears on that card instead of
    /// a second one. Empty when the spawn came from a source with no call.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent_call: String,
}

impl ChildDescriptor {
    /// Describe one child agent and its run mode.
    pub fn new(
        agent_id: impl Into<String>,
        agent_type: impl Into<String>,
        run_mode: ChildRunMode,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            agent_type: agent_type.into(),
            description: String::new(),
            run_mode,
            backend: None,
            parent_call: String::new(),
        }
    }

    /// Attach the delegating call's task summary.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Attach the external program this child runs behind.
    pub fn with_backend(mut self, backend: impl Into<String>) -> Self {
        self.backend = Some(backend.into());
        self
    }

    /// Attach the parent tool call that delegated this child.
    pub fn with_parent_call(mut self, call_id: impl Into<String>) -> Self {
        self.parent_call = call_id.into();
        self
    }
}

/// A message carried on the agent bus. Enumerated so subscribers match
/// on kind without parsing strings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BusMessage {
    /// Per-turn progress from a running child.
    Progress {
        child: ChildDescriptor,
        turn: u32,
        tokens: u64,
        tool_uses: u32,
        last_activity: Option<String>,
    },
    /// Terminal state with a self-contained child descriptor.
    Completed {
        child: ChildDescriptor,
        status: CompletionStatus,
        summary: String,
    },
    /// A message delivered to a child's inbox (parent -> child).
    Inbox { text: String },
    /// Announced before the child's first status event.
    Spawned { child: ChildDescriptor },
    /// A child asks the parent to approve a guarded tool call. Published on
    /// the global permission-request topic; the parent server subscribes,
    /// surfaces the ask through its existing wire-approval flow, and
    /// publishes a PermissionResponse on the per-request response topic.
    PermissionRequest {
        child_id: String,
        subagent_type: String,
        call_id: String,
        tool: String,
        input: serde_json::Value,
        /// Why the child's gate asked, carried so the parent's card explains
        /// the call with the cause the child's gate found rather than a
        /// second evaluation in the parent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<AskReason>,
    },
    /// The parent's decision for a child's permission ask. Published on the
    /// per-request response topic the child subscribed to before it
    /// published the request, so no broadcast lag is possible.
    PermissionResponse {
        call_id: String,
        approved: bool,
        updated_input: Option<serde_json::Value>,
        scope: String,
    },
    /// A child announced itself at spawn, before its first turn. Published on
    /// the global progress topic so a client that renders child threads
    /// learns the child's session id before any of its own updates arrive.
    ChildStarted { child: ChildDescriptor },
    /// A live update from a running child's own session: its assistant text
    /// and reasoning, keyed by the child's id. Tool progress is not carried,
    /// because a call's start and result travel as durable session events on
    /// the parent path and a lone progress update would name a call the
    /// client never opened. A host that renders child threads forwards these
    /// under that id; a host that renders only the parent card ignores them.
    ChildUpdate {
        child_id: String,
        /// Boxed: a session update is much larger than the status messages
        /// sharing this enum, and every parked copy pays for the widest
        /// variant.
        update: Box<SessionUpdate>,
    },
}

/// The agent bus type alias: InProcBus instantiated with the domain
/// message type.
pub type AgentBus = InProcBus<BusMessage>;

/// Build a topic string for a child's progress channel. Per-child targeted
/// channel for a watcher that already learned the id from Spawned. The
/// status publisher also fans Progress out to the global progress topic so
/// a watcher subscribed before any child spawns cannot lose a one-shot
/// message to the subscribe-after-publish race.
pub fn progress_topic(agent_id: &str) -> String {
    format!("task.{agent_id}.progress")
}

/// Build a topic string for a child's completion channel. Per-child targeted
/// channel for a watcher that already learned the id from Spawned. The
/// status publisher also fans Completed out to the global completion topic
/// so a watcher subscribed before any child spawns cannot lose the terminal
/// event: a per-child subscribe that lands after the child already completed
/// would miss the one-shot Completed entirely (broadcast does not replay
/// history), leaving the parent notification lost and the footer strip stuck
/// on running.
pub fn completed_topic(agent_id: &str) -> String {
    format!("task.{agent_id}.completed")
}

/// The global progress topic for watchers subscribed before children spawn.
pub fn global_progress_topic() -> &'static str {
    "agents.progress"
}

/// The global completion topic: a watcher subscribes once at startup (before
/// any child spawns) and demuxes by the agent_id each Completed carries.
/// Subscribe-before-publish guarantees the terminal event is never lost to a
/// per-child subscribe landing after the child already completed. The status
/// publisher fans out to this + the per-child channel.
pub fn global_completed_topic() -> &'static str {
    "agents.completed"
}

/// The global topic a watcher subscribes to before any child spawns: the
/// runtime publishes Spawned here so the watcher learns each new child's id
/// and type and can subscribe to that child's progress and completed topics
/// before the first turn lands.
pub fn spawned_topic() -> &'static str {
    "agents.spawned"
}

/// The global topic the parent server subscribes to for child permission
/// asks. A child publishes a PermissionRequest here; the parent routes it
/// through its wire-approval flow and publishes the PermissionResponse on
/// the per-request response topic.
pub fn permission_request_topic() -> &'static str {
    "agents.permission_request"
}

/// The per-request topic a child subscribes to BEFORE publishing its
/// PermissionRequest. Subscribe-before-publish guarantees the child's
/// receiver exists when the parent later publishes the PermissionResponse,
/// so no broadcast lag can drop the decision.
pub fn permission_response_topic(child_id: &str, call_id: &str) -> String {
    format!("task.{child_id}.permission_response.{call_id}")
}

/// The global topic carrying every running child's own live session updates.
/// A host subscribes once, before any child spawns, and demuxes by the child
/// id each update carries.
pub fn global_child_update_topic() -> &'static str {
    "agents.child_update"
}

#[cfg(test)]
mod tests;
