//! agent::status — the read-only snapshot a host reads to render the
//! session-health commands (/context, /status, /sandbox), plus the cumulative
//! usage accumulator and the context occupancy figure it reports. The host
//! composes only the mode and session id around the snapshot; everything the
//! engine owns stays here, and the host never names a resilience type.
//!
//! The snapshot is cheap to build: one breaker lock, one accumulator lock,
//! one provider capability call. No await, no channel.

mod accumulator;
pub(crate) mod obs_wire;
mod occupancy;
pub(crate) mod redundancy;
mod seed;

pub(crate) use accumulator::SharedUsage;
pub use accumulator::UsageAccumulator;
#[cfg(test)]
pub(crate) use occupancy::OccupancyState;

use std::sync::Arc;

use houyicoder_protocol::frontend::status::OccupancySource;
use houyicoder_protocol::llm::Usage;

use crate::agent::Runner;
use crate::agent::append::new_event;
use crate::agent::hook::registry::HookEntry;
use crate::agent::memory::MemoryGateState;
use crate::observability::evolution::RedundantCall;
use houyicoder_api::skill::SkillSnapshot;
use houyicoder_api::undo::UndoHistoryPort;
use houyicoder_api::undo::UndoOutcome;
use houyicoder_context::{SessionEvent, SessionId};
use std::mem::take;
use std::time::Duration;

/// A point-in-time view of the runner's live state for the host to render.
/// Carries only engine-owned state; the mode and session id live in the host
/// (the permission gate and the session handle), so the host composes them
/// around this snapshot rather than the runner echoing them back.
///
/// The breaker fields are deliberately layering-neutral: a state label, a
/// pre-rendered reason string, and a duration. The host renders these as
/// plain strings + a number — it never names a resilience enum, so the
/// dependency stays Presentation -> core -> resilience (the engine matches
/// the resilience type and renders it; the host only prints).
#[derive(Debug, Clone)]
pub struct StatusSnapshot {
    /// The model id the runner sends in CompletionRequest.model.
    pub model: String,
    /// The breaker state as a render label ("Closed" / "Open" / "HalfOpen");
    /// None when the runner has no breaker (tests, the stub path).
    pub breaker_state: Option<&'static str>,
    /// The last trip reason, pre-rendered to a human string, when the breaker
    /// is or was Open. None when the breaker never tripped or none is attached.
    pub breaker_reason: Option<String>,
    /// Remaining cool-down when the breaker is Open and the cool-down has not
    /// elapsed; None otherwise. The host renders the secs; it does not need to
    /// know about the resilience type behind it.
    pub breaker_cool_down: Option<Duration>,
    /// Cumulative provider-reported usage across the whole session, including
    /// the turns a prior runner drove before a reopen, which the accumulator
    /// takes from the log at construction. Inclusive totals plus the
    /// non-overlapping breakdown; see the protocol layer's Usage doc.
    pub cumulative_usage: Usage,
    /// The input_tokens of the last recorded call: the provider's own count
    /// for it, whether this runner made that call or a reopen read it from the
    /// log. Kept as the billing fact, separate from the occupancy figure.
    pub last_input_tokens: u32,
    /// The current context occupancy figure: the last provider-reported input
    /// plus output, or the assembled request estimate when no report is
    /// current. None until the session has a figure.
    pub context_used_tokens: Option<u32>,
    /// The resolved context window for the active model — the value
    /// resolve_capabilities returns (a learned enforced limit, the catalog,
    /// or the provider caps fallback). Exposed so the host can render
    /// last_input / window (XX%) without importing provider types. Reads
    /// the live active_model so a /model switch appears immediately.
    pub context_window: u32,
    /// The token count at which compaction fires for the active model.
    pub context_budget_tokens: u32,
    /// Whether the occupancy figure is measured or estimated.
    pub context_source: Option<OccupancySource>,
    /// Whether automatic compaction is currently enabled for the session.
    pub auto_compact_enabled: bool,
    /// Total tool calls the model asked for. Each one is either an execution
    /// (success or error), a refusal, or a call answered without running.
    /// Shows how chatty the agent is.
    pub tool_calls: u32,
    /// Tool executions that returned a value (not an error payload).
    pub tool_success: u32,
    /// Tool executions that errored (an {"error": ..} payload).
    pub tool_errors: u32,
    /// Tool calls refused before they ran: the user declined the approval
    /// card, or a hook denied, asked about, or gave feedback on the call.
    /// Counted apart from errors because no execution happened.
    pub tool_refused: u32,
}

impl Runner {
    /// Drain the queued startup warnings (bad settings fields, network-policy
    /// typos) so the host can push them as initial transcript system lines at
    /// pair time. Synchronous + before the run loop, so the warnings land
    /// before any run output — no async-sink race with later assertions.
    /// Drains the queue so a second call returns empty.
    pub fn drain_startup_warnings(&self) -> Vec<String> {
        take(
            &mut *self
                .startup_warnings
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Queue a startup warning the serve loop drains on first paint. Used by
    /// the resume path to surface a workspace mismatch the user should know.
    pub fn push_startup_warning(&self, warning: String) {
        if let Ok(mut guard) = self.startup_warnings.lock() {
            guard.push(warning);
        }
    }

    /// Clear the session's in-memory log state and record the clear as
    /// a durable boundary marker.
    ///
    /// The host calls this on /clear. The log state is dropped first so the marker
    /// appended afterwards is the only event in the fresh log state: the boundary
    /// stays visible to an in-process reader while the pre-clear history is
    /// gone from it, and the durable log keeps the whole sequence.
    pub async fn reset_trajectory(&self, session: SessionId) {
        let prior_turn = match self.observability.lock() {
            Ok(ol) => ol.turn_coords().0,
            Err(_) => 0,
        };
        self.store.reset_trajectory(session);
        if let Err(e) = self
            .store
            .append(new_event(
                session,
                SessionEvent::ContextCleared { prior_turn },
            ))
            .await
        {
            tracing::warn!("context cleared append failed: {e}");
        }
    }

    /// The names + descriptions of every tool registered on this runner, in
    /// registry order. The /tools command renders this for capability
    /// discoverability — the host (and user) can see what the agent can do
    /// without reading source. Returns (name, description) pairs so the host
    /// never imports the provider's ToolDef type — the layering stays
    /// Presentation -> core -> provider.
    pub fn tools_snapshot(&self) -> Vec<(String, String)> {
        self.tools
            .tool_defs()
            .into_iter()
            .map(|d| (d.name, d.description))
            .collect()
    }

    /// List all registered hooks for the /hooks visibility command. Empty when
    /// no hook registry is configured. Returns core HookEntry (name, events,
    /// source); the server converts to the protocol DTO.
    pub fn hooks_list(&self) -> Vec<HookEntry> {
        self.hooks.as_ref().map(|r| r.list()).unwrap_or_default()
    }

    /// List model-invocable skills paired with their discovery origin, for
    /// the /skills visibility command. The server converts to the protocol DTO.
    /// Empty when no skill registry is configured.
    pub fn skills_snapshot(&self) -> Vec<SkillSnapshot> {
        self.skill_registry
            .as_ref()
            .map(|r| r.list_with_origin())
            .unwrap_or_default()
    }

    /// Snapshot of flagged redundant tool calls this session, for the
    /// /trajectory pane (the self-evolution reward signal surface). Clones
    /// the records (they stay for future queries); empty when the tracker
    /// caught nothing.
    pub fn redundancy_snapshot(&self) -> Vec<RedundantCall> {
        self.redundancy
            .lock()
            .map(|t| t.records().iter().cloned().collect())
            .unwrap_or_default()
    }

    /// List every stored memory as a frontmatter-only summary (no body), for
    /// the /memory command. Empty when no memory provider is configured.
    pub fn memory_list(&self) -> Vec<houyicoder_context::MemorySummary> {
        self.memory.list()
    }

    /// List every archived memory across scopes as a frontmatter summary.
    pub fn memory_archived_list(&self) -> Vec<houyicoder_context::MemorySummary> {
        self.memory.list_archived()
    }

    /// Fetch the full body of one memory by key, for /memory <key>. None when
    /// no provider is configured or the key is absent.
    pub fn memory_show(&self, key: &str) -> Option<houyicoder_context::MemoryEntry> {
        self.memory.show(key)
    }

    /// Forget one memory by key + scope (the /memory pane d action + /memory
    /// forget command). The scope label (user / project / auto) routes the
    /// delete to the matching storage root so forgetting a user/project row
    /// deletes the explicit file, not just the auto-scope copy. Returns Err
    /// when no provider is configured or the delete fails (absent key, bad path).
    /// The caller re-lists to refresh the pane.
    pub fn memory_forget(
        &self,
        key: &str,
        scope: &str,
    ) -> Result<(), houyicoder_context::MemoryError> {
        self.memory.forget(key, scope)
    }

    /// Restore an archived memory by key and scope back into active use.
    pub fn memory_restore(
        &self,
        key: &str,
        scope: &str,
    ) -> Result<(), houyicoder_context::MemoryError> {
        self.memory.restore(key, scope)
    }

    /// Read the memory gate state (auto-memory, auto-dream) for the /memory
    /// pane. The switches are runtime-flippable atomics shared with the
    /// drive loop, so a change lands on the next gate check with no restart.
    /// Pure read; the caller owns persistence (the layering keeps the config
    /// crate out of core, so the persist call lives in the service boundary).
    pub fn memory_gate_state(&self) -> MemoryGateState {
        self.memory.gate_state()
    }

    /// Set the auto-memory switch. The drive loop gates turn-entry recall
    /// and the background extractor on this same atomic, so the change takes
    /// effect on the next gate check. Does not persist; the caller writes
    /// the resulting state to the settings file.
    pub fn set_auto_memory(&self, enabled: bool) {
        self.memory.set_auto_memory(enabled);
    }

    /// Set the auto-dream switch. The drive loop gates the background
    /// consolidation dream on this same atomic, so the change takes effect
    /// on the next gate check. Does not persist.
    pub fn set_auto_dream(&self, enabled: bool) {
        self.memory.set_auto_dream(enabled);
    }

    /// Enable or disable inline payload folding. When disabled the fold
    /// planner skips its batch, so the request carries the full unfolded
    /// payload history. The benchmark uses this to compare folded and
    /// unfolded context at the same token volume.
    pub fn set_payload_folding(&self, enabled: bool) {
        self.cached_prefix.set_folding_enabled(enabled);
    }

    /// Install recovery state for destructive operations. The composition
    /// root calls this after constructing the runner, passing the same undo
    /// history handle it gave the shell tool so push and pop share one stack.
    pub fn set_undo(&mut self, undo: Arc<dyn UndoHistoryPort>) {
        self.undo = Some(undo);
    }

    /// Undo the most recent recoverable operation through the installed port.
    pub fn undo_last(&self) -> UndoOutcome {
        self.undo
            .as_ref()
            .map(|undo| undo.undo_last())
            .unwrap_or(UndoOutcome::Empty)
    }

    /// Prune expired snapshots + enforce a size cap. Called from Runner::run()
    /// at the start of each run. Snapshots referenced by the undo stack
    /// are protected from pruning.
    pub fn prune_snapshots(&self) {
        if let Some(undo) = &self.undo {
            undo.prune(self.snapshot_ttl_secs, self.snapshot_size_cap_bytes);
        }
    }

    /// Schedule snapshot retention on the blocking pool so a large deletion
    /// never blocks the async turn loop or delays cancellation handling.
    pub(crate) fn spawn_prune_snapshots(&self) {
        if let Some(undo) = &self.undo {
            undo.spawn_prune(self.snapshot_ttl_secs, self.snapshot_size_cap_bytes);
        }
    }

    /// The undo stack depth (for the host to show undoable ops count).
    pub fn undo_depth(&self) -> usize {
        self.undo.as_ref().map(|undo| undo.depth()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests;
