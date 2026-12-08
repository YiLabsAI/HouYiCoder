//! Runner wiring for agent-tool dispatch: the spawn port and agent identity
//! the per-call ToolCtx carries. Split from the runner module root to stay
//! under the file-size gate.

use std::sync::Arc;

use houyicoder_api::background::BackgroundTaskControl;
use houyicoder_api::spawn::{AgentIdentity, SpawnHandle};

use crate::agent::Runner;
use crate::agent::multi_agent::registry::AgentDefinition;

impl Runner {
    /// Attach the spawn port the agent tool launches children through.
    pub fn with_spawn_handle(mut self, handle: Arc<dyn SpawnHandle>) -> Self {
        self.spawn_handle = Some(handle);
        self
    }

    /// Attach the port the task-stop tool uses to end a background command this
    /// session started.
    pub fn with_background_tasks(mut self, control: Arc<dyn BackgroundTaskControl>) -> Self {
        self.background_tasks = Some(control);
        self
    }

    /// Set the running agent's identity (depth 0 for a top-level runner;
    /// spawn_child sets depth + 1 and the subagent type on children).
    pub fn with_agent_identity(mut self, identity: AgentIdentity) -> Self {
        self.agent_identity = identity;
        self
    }

    /// The identity dispatches carry. pub(crate) for the dispatch site.
    pub(crate) fn agent_identity(&self) -> &AgentIdentity {
        &self.agent_identity
    }

    /// The spawn port dispatches carry, if one is attached.
    pub fn spawn_handle(&self) -> Option<&Arc<dyn SpawnHandle>> {
        self.spawn_handle.as_ref()
    }

    /// The background-task port dispatches carry, if one is attached.
    pub fn background_tasks(&self) -> Option<&Arc<dyn BackgroundTaskControl>> {
        self.background_tasks.as_ref()
    }

    /// Route a steering text into a running child's inbox (the teammate-view
    /// input path). Delegates to the spawn handle's bus; Err when no
    /// multi-agent runtime is attached or the child has no inbox.
    pub fn steer_child(&self, child_id: &str, text: String) -> Result<(), String> {
        match self.spawn_handle.as_ref() {
            Some(h) => h.send_to_child_inbox(child_id, text),
            None => Err("no spawn handle wired".into()),
        }
    }

    /// Abort the viewed child's current turn without killing the run (the
    /// teammate-view Esc path). Delegates to the spawn handle's child
    /// registry; returns false when no runtime is attached or the child is
    /// not in a live turn. Non-terminal: the child's drive loop appends an
    /// interrupt marker + starts the next turn.
    pub fn cancel_child(&self, child_id: &str) -> bool {
        match self.spawn_handle.as_ref() {
            Some(h) => h.cancel_child_turn(child_id),
            None => false,
        }
    }

    /// Kill a background (async) child: cancel its lifecycle token so the
    /// drive loop returns Interrupted (terminal), distinct from
    /// cancel_child which only aborts the current turn (non-terminal).
    /// Delegates to the spawn handle's child registry; returns false when
    /// no runtime is attached or the child is no longer live (dropped).
    pub fn kill_child(&self, child_id: &str) -> bool {
        match self.spawn_handle.as_ref() {
            Some(h) => h.kill_child(child_id),
            None => false,
        }
    }

    /// Hand a running foreground child to the background (the fleet strip
    /// promote path). Returns false when no runtime is attached or the child
    /// is not a live foreground child.
    pub fn background_child(&self, child_id: &str) -> bool {
        match self.spawn_handle.as_ref() {
            Some(h) => h.background_child(child_id),
            None => false,
        }
    }

    /// Kill every live background child at once (the fleet kill-all path).
    /// Returns the count killed; 0 when no runtime is attached.
    pub fn kill_all_children(&self) -> usize {
        match self.spawn_handle.as_ref() {
            Some(h) => h.kill_all_children(),
            None => 0,
        }
    }

    /// Cancel every live child and join each detached background driver to
    /// completion, so a child's finalize tail is not left running past the
    /// host's release of the session write lock. Resolves immediately when no
    /// spawn handle is attached.
    pub fn join_children(&self) -> houyicoder_async::PFut<'_, ()> {
        match self.spawn_handle.as_ref() {
            Some(h) => h.join_children(),
            None => Box::pin(async {}),
        }
    }

    /// Install the sub-agent types the model may delegate to, so the system
    /// prompt can announce them and the /agents command can list them. Set
    /// once at the composition root.
    pub fn set_agent_types(&self, defs: Vec<AgentDefinition>) {
        self.context_builder.set_agent_types(defs);
    }

    /// The delegatable sub-agent types, sorted by type. Read by the server
    /// when the TUI's /agents command queries the registered types. The
    /// system prompt's directory section is derived from these same
    /// definitions, so the answer here and the paragraph the model is told
    /// cannot disagree.
    pub fn agent_types(&self) -> Vec<AgentDefinition> {
        self.context_builder.agent_types()
    }
}

#[cfg(test)]
mod tests;
