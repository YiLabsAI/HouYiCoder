//! The multi-agent runtime: the SpawnHandle impl the agent tool calls.
//! Holds the parent's components (registry, store, provider, tools, config,
//! worktree controller, cwd) and on a foreground spawn drives the child runner to
//! a terminal state, records the SubagentReturn boundary, and returns the
//! result the tool maps into its tool_result.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use houyicoder_api::hook_fire::HookFire;
use houyicoder_api::launcher::ProcessLauncher;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::session::SessionLog;
use houyicoder_api::skill::SkillRegistry;
use houyicoder_api::spawn::{
    ChildOutputView, ChildTaskSummary, PendingChildPermission, SpawnArgs, SpawnFailure,
    SpawnHandle, SpawnOutcome,
};
use houyicoder_api::tool::ToolCtx;
use houyicoder_async::CancellationToken;
use houyicoder_async::PFut;
use houyicoder_async::bus::MessageBus;
use houyicoder_context::{HookEventKind, HookFirePayload, SessionDescriptorStore, SessionId};
use houyicoder_core::agent::multi_agent::bus_types::AgentBus;
use houyicoder_core::agent::multi_agent::bus_types::BusMessage;
use houyicoder_core::agent::multi_agent::completion_route::CompletionRoute;
use houyicoder_core::agent::multi_agent::concurrency_gate::ConcurrencyGate;
use houyicoder_core::agent::multi_agent::record_subagent_return_with_metrics;
use houyicoder_core::agent::multi_agent::registry::AgentRegistry;

use crate::mcp::McpConnections;
use futures::future::join_all;
use houyicoder_core::agent::multi_agent::registry::delegatable_agents;
use houyicoder_core::agent::multi_agent::spawn::{ChildHandle, RunnerInheritance, TriggerSource};
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::worktree_controller::WorktreeController;
use houyicoder_core::agent::{ConditionalSkillActivator, HookRegistry};
use houyicoder_core::agent::{RunOutcome, RunResult, Runner, ToolRegistry};
use houyicoder_permission::ModeGate;
use std::env::current_dir;
use std::mem::take;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::oneshot::{Receiver, Sender, channel};
use tokio::task::AbortHandle;
use tokio::task::JoinHandle;
use tokio::time::timeout;

mod children;
mod drive;
mod fleet_query;
mod registry_load;
mod return_locks;
pub(crate) use drive::permission_request_from;
pub(crate) use registry_load::load_agent_registry;
mod orphan_reconcile;
use children::{
    AcquiredChildSlot, ChildEntry, ChildReservation, ChildSlotGuard, ChildWatch, RunningChildren,
    join_child,
};
use external_children::ExternalChildren;
use orphan_reconcile::ScanGeneration;
use return_locks::ReturnWriteLocks;
mod bus_announce;
pub(super) mod child_stream;
mod external_children;
mod provenance;
mod spawn_exec;
mod strip;
pub(crate) use strip::last_assistant_text;

/// Per-child budget the shutdown join gives a child's finalize tail before
/// aborting it. Generous for real cleanup work (worktree removal, boundary
/// writes) so a healthy tail finishes inside it; the abort backstop keeps a
/// wedged task from holding the lock forever. Under test the budget
/// shrinks so the backstop path is exercisable in milliseconds.
#[cfg(not(test))]
const CHILD_JOIN_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const CHILD_JOIN_TIMEOUT: Duration = Duration::from_millis(200);

/// The parent components a child runner is built from: one bundle shared by
/// the composition root, the runtime constructor, and the spawn path, instead
/// of seven loose arguments at each hop.
pub struct MultiAgentDeps {
    pub registry: Arc<dyn AgentRegistry>,
    pub store: Arc<dyn SessionLog>,
    pub provider: Arc<dyn ModelProvider>,
    pub tools: ToolRegistry,
    pub config: RunnerConfig,
    pub worktree_controller: Option<Arc<WorktreeController>>,
    /// The workspace the child's env-block cwd; None falls back to the
    /// process cwd, resolved once at construction.
    pub workspace: Option<PathBuf>,
    /// The in-process message bus shared by parent + all children.
    /// The parent subscribes to child progress/completed topics; the
    /// bus routes parent→child inbox messages. None when async is
    /// not yet wired (sync-only mode).
    pub bus: Option<Arc<AgentBus>>,
    /// Descriptor store used to stamp child provenance so the resume picker can
    /// filter subagent sessions out.
    pub descriptor_store: Option<Arc<dyn SessionDescriptorStore>>,
    /// The parent's skill registry, shared with every child: a child holds the
    /// Skill tool, and without it the tool has no listing or resolver behind
    /// it. The activator travels with it, since it is what hides a
    /// paths-gated skill until those paths are touched.
    pub skill_registry: Option<Arc<dyn SkillRegistry>>,
    pub conditional: Option<Arc<dyn ConditionalSkillActivator>>,
    /// The parent's hook registry, so a child's own tool calls meet the same
    /// write-time gates instead of becoming a path around them.
    pub hooks: Option<Arc<HookRegistry>>,
    /// The process launcher an external ACP child spawns through. Defaults
    /// to the standard launcher when the composition root supplies none.
    pub launcher: Arc<dyn ProcessLauncher>,
    /// The parent's permission gate, consulted when an external child's
    /// permission ask is intercepted. None leaves interception to the fence
    /// and the bus alone.
    pub mode_gate: Option<Arc<dyn ModeGate>>,
    /// The parent's external tool servers, when the session runs any. A
    /// child that may read resources is handed tools scoped to the servers
    /// its definition mounts.
    pub mcp: Option<Arc<McpConnections>>,
}

#[derive(Clone)]
pub struct MultiAgentRuntime {
    registry: Arc<dyn AgentRegistry>,
    store: Arc<dyn SessionLog>,
    provider: Arc<dyn ModelProvider>,
    tools: ToolRegistry,
    config: RunnerConfig,
    worktree_controller: Option<Arc<WorktreeController>>,
    bus: Option<Arc<AgentBus>>,
    gate: Arc<ConcurrencyGate>,
    /// The single shared-tree write slot. It is not reentrant, so a writer
    /// that spawned another writer would wait on the parent holding the
    /// slot; the rule that a child never spawns a child keeps that
    /// unreachable.
    shared_tree_gate: Arc<ConcurrencyGate>,
    children: Arc<Mutex<HashMap<String, ChildEntry>>>,
    running: Arc<Mutex<RunningChildren>>,
    descriptor_store: Option<Arc<dyn SessionDescriptorStore>>,
    skill_registry: Option<Arc<dyn SkillRegistry>>,
    conditional: Option<Arc<dyn ConditionalSkillActivator>>,
    hooks: Option<Arc<HookRegistry>>,
    inherited: RunnerInheritance,
    delegation_wait_ms: u64,
    reserved: Arc<Mutex<HashSet<String>>>,
    orphan_scan: ScanGeneration,
    return_locks: ReturnWriteLocks,
    pending_permissions: Arc<Mutex<Vec<PendingChildPermission>>>,
    /// The launcher an external ACP child spawns through.
    launcher: Arc<dyn ProcessLauncher>,
    /// The parent's permission gate for intercepting external child asks.
    mode_gate: Option<Arc<dyn ModeGate>>,
    /// The parent's external tool servers, when the session started any.
    mcp: Option<Arc<McpConnections>>,
    /// Live external children, so a fleet stop reaches a process child the
    /// in-process registry cannot hold.
    pub(super) external_children: ExternalChildren,
    /// The workspace an external child runs in, resolved once at construction.
    pub(super) cwd: PathBuf,
    #[cfg(test)]
    wall_clock_floor: Duration,
}

/// One live child: its runner (Weak, so a finished child drops the entry's
/// reach) and its lifecycle cancel token. The token is level-triggered and
/// exists from the spawn boundary, so a shutdown stop issued before the
/// child's first run still reaches it.
impl MultiAgentRuntime {
    pub fn new(deps: MultiAgentDeps) -> Self {
        Self {
            registry: deps.registry,
            store: deps.store,
            provider: deps.provider,
            tools: deps.tools,
            config: deps.config,
            worktree_controller: deps.worktree_controller,
            cwd: deps
                .workspace
                .unwrap_or_else(|| current_dir().unwrap_or_default()),
            bus: deps.bus,
            gate: Arc::new(ConcurrencyGate::new(
                ConcurrencyGate::DEFAULT_CAP,
                ConcurrencyGate::DEFAULT_QUEUE_CAP,
            )),
            // One writer at a time in the parent's tree; the queue lets a
            // second foreground writer wait its turn instead of failing. The
            // child cap bounds the waiters, so the queue never fills and a
            // writer is never refused for waiting.
            shared_tree_gate: Arc::new(ConcurrencyGate::new(1, ConcurrencyGate::DEFAULT_CAP)),
            children: Arc::new(Mutex::new(HashMap::new())),
            running: Arc::new(Mutex::new(RunningChildren::default())),
            descriptor_store: deps.descriptor_store,
            skill_registry: deps.skill_registry,
            conditional: deps.conditional,
            hooks: deps.hooks,
            launcher: deps.launcher,
            mode_gate: deps.mode_gate,
            mcp: deps.mcp,
            external_children: ExternalChildren::default(),
            inherited: RunnerInheritance::default(),
            delegation_wait_ms: 0,
            reserved: Arc::new(Mutex::new(HashSet::new())),
            orphan_scan: ScanGeneration::default(),
            return_locks: ReturnWriteLocks::default(),
            pending_permissions: Arc::new(Mutex::new(Vec::new())),
            #[cfg(test)]
            wall_clock_floor: spawn_exec::DEFAULT_MAX_WALL_CLOCK,
        }
    }

    #[cfg(test)]
    pub(super) fn with_test_wall_clock(mut self, floor: Duration) -> Self {
        self.wall_clock_floor = floor;
        self
    }

    pub(super) fn wall_clock_floor(&self) -> Duration {
        #[cfg(test)]
        {
            self.wall_clock_floor
        }
        #[cfg(not(test))]
        {
            spawn_exec::DEFAULT_MAX_WALL_CLOCK
        }
    }

    /// Install the parent's compaction components on every child this runtime
    /// spawns. The composition root calls this once, before the runtime is
    /// shared, because the components are fixed for the session.
    pub(super) fn with_inheritance(mut self, inherited: RunnerInheritance) -> Self {
        self.inherited = inherited;
        self
    }

    /// Claim a session id a spawn is about to continue.
    ///
    /// None while the id is running or already claimed: a resume that cannot
    /// claim its target must not write into a session another run owns. The
    /// claim is released by the guard, so the caller must keep it until the
    /// child's task ends.
    pub(super) fn reserve_child(&self, child_id: &str) -> Option<ChildReservation> {
        let running = self
            .children
            .lock()
            .map(|mut registry| {
                registry.retain(|_, entry| entry.runner.upgrade().is_some());
                registry.contains_key(child_id)
            })
            .unwrap_or(true);
        if running {
            return None;
        }
        let Ok(mut reserved) = self.reserved.lock() else {
            return None;
        };
        if !reserved.insert(child_id.to_string()) {
            return None;
        }
        Some(ChildReservation::new(
            child_id.to_string(),
            Arc::clone(&self.reserved),
        ))
    }

    /// Register a live child runner so a later per-turn abort can reach it.
    /// The entry's runner Weak drops to nothing when the child's Arc is
    /// released (the child's task ends); cancel_child_turn prunes the entry
    /// it queries. To keep a long-lived parent's registry from accumulating
    /// stale entries for completed children that were never Esc'd, sweep
    /// dead entries on each register (amortized: one sweep per spawn, not
    /// per poll).
    pub(super) fn register_child(
        &self,
        child_id: &str,
        runner: &Arc<Runner>,
        cancel: CancellationToken,
        completion_route: Option<Arc<CompletionRoute>>,
        handover: Option<Arc<Notify>>,
    ) {
        if let Ok(mut g) = self.children.lock() {
            g.retain(|_, entry| entry.runner.upgrade().is_some());
            g.insert(
                child_id.to_string(),
                ChildEntry {
                    runner: Arc::downgrade(runner),
                    cancel,
                    completion_route,
                    handover,
                },
            );
        }
    }

    /// Acquire a child slot before any spawn side effect.
    ///
    /// Returns None once shutdown has closed the gate, or if the lock is
    /// poisoned.
    fn acquire_child_slot(&self, close: CancellationToken) -> Option<AcquiredChildSlot> {
        self.running
            .lock()
            .ok()
            .and_then(|mut g| g.acquire_slot(close))
    }

    /// Whether shutdown has closed the gate. A cheap read the foreground path
    /// takes before queueing for a concurrency slot; a poisoned lock reads as
    /// true (fail closed), and the later admission still refuses atomically.
    fn is_shutting_down(&self) -> bool {
        self.running.lock().map(|g| g.closing).unwrap_or(true)
    }

    /// Replace the concurrency gate. Production uses the default gate from
    /// new(); tests inject a small-cap gate to exercise saturation without
    /// spinning up many real children.
    pub(super) fn with_gate(mut self, gate: Arc<ConcurrencyGate>) -> Self {
        self.gate = gate;
        self
    }

    /// Override the foreground delegation wait budget. Tests drive a small
    /// budget to exercise the auto-background path in milliseconds.
    /// The parent's parked-ask table, shared with a process child so an ask
    /// it publishes is one the host can verify rather than discard.
    pub fn pending_child_permissions(&self) -> Arc<Mutex<Vec<PendingChildPermission>>> {
        Arc::clone(&self.pending_permissions)
    }

    pub(super) fn with_delegation_wait_ms(mut self, ms: u64) -> Self {
        self.delegation_wait_ms = ms;
        self
    }
}

/// Install the sub-agent types the model may delegate to (registered, minus
/// denied) on the runner, so the system prompt can announce them and the
/// /agents command can list them. Session-stable: the registry is fixed for
/// the session, so the prompt's bytes do not change across turns.
impl SpawnHandle for MultiAgentRuntime {
    fn spawn(
        &self,
        ctx: &ToolCtx,
        args: SpawnArgs,
    ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
        // Extract the per-call context into owned values before the async
        // block so the returned future borrows nothing (its lifetime is that
        // of &self, but the captures are owned clones).
        let parent_sid = match ctx.session_id {
            Some(s) => s,
            None => {
                return Box::pin(async { Err(SpawnFailure::CapabilityDenied) });
            }
        };
        let depth = ctx.agent_identity.as_ref().map(|i| i.depth).unwrap_or(0);
        let cancel = ctx.cancel.clone();
        let hook_fire = ctx.hook_fire.clone();
        let this = self.clone();
        let trigger = TriggerSource::ModelTool {
            tool_call_id: ctx.call_id.clone(),
        };
        if args.run_in_background {
            Box::pin(spawn_exec::run_background_spawn(
                this, parent_sid, depth, hook_fire, trigger, args,
            ))
        } else {
            Box::pin(spawn_exec::run_foreground_spawn(
                this, parent_sid, depth, cancel, hook_fire, trigger, args,
            ))
        }
    }

    fn kill_all_children(&self) -> usize {
        let registry = match self.children.lock() {
            Ok(g) => g,
            Err(_) => return 0,
        };
        let mut killed = 0;
        for entry in registry.values() {
            if let Some(runner) = entry.runner.upgrade() {
                runner.abort();
                killed += 1;
            }
        }
        killed
    }

    fn join_children(&self) -> PFut<'_, ()> {
        let children = Arc::clone(&self.children);
        let running = Arc::clone(&self.running);
        let worktree_controller = self.worktree_controller.clone();
        Box::pin(async move {
            // End the children's tokens and close the gate under both locks.
            // The guards must not live across the awaits below (a mutex guard
            // is not Send), so the inner scope drops both before the first
            // yield. The lock order and the absence of an await under either
            // lock keep an admission racing the shutdown seeing a cancelled
            // token or a closed gate, never neither. A poisoned lock still
            // holds a consistent map, so it is recovered and enumerated.
            let live: Vec<Arc<Runner>> = {
                let mut gate = running.lock().unwrap_or_else(PoisonError::into_inner);
                let kids = children.lock().unwrap_or_else(PoisonError::into_inner);
                for entry in kids.values() {
                    entry.cancel.cancel();
                }
                for child in gate.children.values() {
                    child.close.cancel();
                }
                gate.close_and_drain();
                kids.values().filter_map(|e| e.runner.upgrade()).collect()
            };
            for runner in &live {
                runner.abort();
            }
            // Take the children set aside above. The gate closed inside the
            // lock, so these are exactly the children admitted before the
            // close.
            let pending = running
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take_drained();
            join_all(
                pending
                    .into_iter()
                    .map(|(_, child)| join_child(child, CHILD_JOIN_TIMEOUT)),
            )
            .await;
            // A child force-aborted before its finalize tail skipped
            // cleanup_child, so its per-child worktree is only reachable
            // through the controller's reclaim map. Every child is joined by
            // now, so reclaim what is left before the parent lease releases.
            if let Some(ctrl) = &worktree_controller {
                ctrl.reclaim_abandoned().await;
            }
        })
    }

    /// First-party spawn from a service/hook caller: same spawn pipeline as
    /// the model path, but the trigger is System{hook} so the durable
    /// boundary records a flow-driven origin. A system trigger introduces no
    /// new bypass — the tool-set narrowing applies the same way. The
    /// capability-token intersection is not yet wired on either path, so
    /// neither path enforces a permission-mode intersection yet. depth is 0
    /// (the caller must be the root session); cancel is None (a system spawn
    /// is detached — the caller cancels via the returned child handle);
    /// hook_fire is None (no per-call seam from a non-tool caller; the first
    /// real consumer wires that).
    fn spawn_system(
        &self,
        parent_sid: houyicoder_context::SessionId,
        hook: &str,
        args: SpawnArgs,
    ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
        let this = self.clone();
        let trigger = TriggerSource::System {
            hook: hook.to_string(),
        };
        if args.run_in_background {
            Box::pin(spawn_exec::run_background_spawn(
                this, parent_sid, 0, None, trigger, args,
            ))
        } else {
            Box::pin(spawn_exec::run_foreground_spawn(
                this, parent_sid, 0, None, None, trigger, args,
            ))
        }
    }

    fn reconcile_orphans(&self, parent_sid: SessionId) -> PFut<'_, ()> {
        Box::pin(orphan_reconcile::run_once(
            &self.orphan_scan,
            &self.store,
            &self.children,
            &self.return_locks,
            parent_sid,
        ))
    }

    fn take_pending_child_permissions(&self) -> Vec<PendingChildPermission> {
        // A snapshot, not a drain: the ask is completed by the response, the
        // timeout, or the cancel that clears it, so a connection that drops
        // again before the user answers must still find it on the next
        // reattach. Draining here lost the card on the second reconnect.
        self.pending_permissions
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    fn list_children(&self, parent_sid: SessionId) -> PFut<'_, Vec<ChildTaskSummary>> {
        let this = self.clone();
        Box::pin(async move { this.fleet_list(parent_sid).await })
    }

    fn child_output(
        &self,
        parent_sid: SessionId,
        child_id: &str,
        offset: usize,
        limit: usize,
    ) -> PFut<'_, Result<ChildOutputView, String>> {
        let this = self.clone();
        let child_id = child_id.to_string();
        Box::pin(async move {
            this.fleet_output(parent_sid, &child_id, offset, limit)
                .await
        })
    }
    /// Route a steering text into a running child's inbox via the shared bus.
    /// The child registered its inbox at spawn; send_inbox errors when the
    /// child is gone (completed + unregistered) or no bus is attached.
    fn send_to_child_inbox(&self, child_id: &str, text: String) -> Result<(), String> {
        match self.bus.as_ref() {
            Some(bus) => bus.send_inbox(child_id, BusMessage::Inbox { text }),
            None => Err("no bus wired".into()),
        }
    }

    /// Abort the viewed child's current turn via its live runner handle. The
    /// child's turn-cancel token is set per turn by the drive loop and
    /// cleared when the turn ends, so this only cancels a running model
    /// call; the run continues (next turn, fresh token). A stale Weak (the
    /// child completed and dropped) is pruned so the registry does not leak
    /// across a long-lived parent.
    fn cancel_child_turn(&self, child_id: &str) -> bool {
        // A process child holds no runner, so its turn stop is the same
        // signal the fleet's stop uses: end the child.
        if self.external_children.stop(child_id) {
            return true;
        }
        let mut registry = match self.children.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(entry) = registry.get(child_id) else {
            return false;
        };
        match entry.runner.upgrade() {
            Some(runner) => {
                runner.cancel_turn();
                true
            }
            None => {
                registry.remove(child_id);
                false
            }
        }
    }

    /// Kill a background child: cancel its lifecycle token (abort, terminal)
    /// via the live runner handle, distinct from cancel_child_turn (per-turn,
    /// non-terminal). A stale Weak (the child completed and dropped) is pruned.
    /// The detached child's finalize_child records the SubagentReturn
    /// boundary (status interrupted), and the concurrency permit releases when
    /// the task ends.
    fn kill_child(&self, child_id: &str) -> bool {
        if self.external_children.stop(child_id) {
            return true;
        }
        let mut registry = match self.children.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(entry) = registry.get(child_id) else {
            return false;
        };
        match entry.runner.upgrade() {
            Some(runner) => {
                runner.abort();
                true
            }
            None => {
                registry.remove(child_id);
                false
            }
        }
    }

    /// Hand a running foreground child to the background: flip the mode its
    /// ending is published with and release the spawn call waiting on it. The
    /// child keeps its runner, slot, and task, so nothing is restarted. A
    /// child already in the background reports false.
    fn background_child(&self, child_id: &str) -> bool {
        // The hand-over promises the child's ending will arrive as a
        // notification, and the bus is what carries one. Without a bus the
        // caller would stop waiting on an answer nobody delivers, so a turn
        // that cannot notify refuses the hand-over.
        if self.bus.is_none() {
            return false;
        }
        let registry = match self.children.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };
        let Some(entry) = registry.get(child_id) else {
            return false;
        };
        let (Some(route), Some(handover)) = (&entry.completion_route, &entry.handover) else {
            return false;
        };
        // Already in the background, or completion was already routed to the
        // inline caller: nothing is waiting on this child any more.
        if !route.route_to_notification() {
            return false;
        }
        handover.notify_one();
        true
    }
}

pub(super) fn install_agent_types(
    runner: &Runner,
    registry: &dyn AgentRegistry,
    denied: &HashSet<String>,
) {
    runner.set_agent_types(delegatable_agents(registry, denied));
}

/// Build the child-spawn port attached to the parent runner, carrying the
/// parent's compaction components into every child.
pub(super) fn build_runtime(
    deps: MultiAgentDeps,
    inherited: RunnerInheritance,
    delegation_wait_ms: u64,
) -> Arc<dyn SpawnHandle> {
    Arc::new(
        MultiAgentRuntime::new(deps)
            .with_inheritance(inherited)
            .with_delegation_wait_ms(delegation_wait_ms),
    )
}

/// Fire SubagentStart at the durable spawn boundary. No-op when no hook-fire
/// seam is wired (no registry). The signal lands in the parent log so replay
/// pairs it with the SubagentSpawn / SubagentReturn boundaries.
pub(super) async fn fire_subagent_start(
    hook_fire: Option<&Arc<dyn HookFire>>,
    parent_sid: SessionId,
    child_str: &str,
    subagent_type: &str,
) {
    if let Some(hf) = hook_fire {
        hf.fire(
            HookEventKind::SubagentStart,
            HookFirePayload::subagent_start(
                parent_sid,
                child_str.to_string(),
                subagent_type.to_string(),
            ),
        )
        .await;
    }
}

/// Fire SubagentStop at the durable return boundary. No-op when no hook-fire
/// seam is wired. status + summary let a hook branch on the terminal kind
/// and inspect the child's last text without reading the transcript.
async fn fire_subagent_stop(
    hook_fire: Option<&Arc<dyn HookFire>>,
    parent_sid: SessionId,
    child_str: &str,
    subagent_type: &str,
    status: &str,
    last_text: Option<String>,
) {
    if let Some(hf) = hook_fire {
        hf.fire(
            HookEventKind::SubagentStop,
            HookFirePayload::subagent_stop(
                parent_sid,
                child_str.to_string(),
                subagent_type.to_string(),
                status.to_string(),
                last_text,
            ),
        )
        .await;
    }
}

/// Map a terminal RunResult to a status label + the summary text the parent
/// sees. FinalOutput carries the answer; other terminals fall back to the
/// last assistant text the child's newest rows hold (the partial result) so a
/// max-turns or interrupted child is not silently empty.
///
/// The child's usage is not read here: the run result carries only its direct
/// provider calls, so the parent records the subtree total instead, read from
/// durable state after the run. See child_subtree_usage.
fn terminal_summary(
    r: RunResult,
    child_tail: &[houyicoder_context::SessionLogEntry],
) -> (String, String) {
    match r.outcome {
        RunOutcome::FinalOutput(t) => ("completed".to_string(), t),
        RunOutcome::MaxTurnsReached { .. } | RunOutcome::BudgetExceeded { .. } => {
            ("max_turns".to_string(), partial_summary(child_tail))
        }
        RunOutcome::Interrupted(_) | RunOutcome::Interruption(_) => {
            ("interrupted".to_string(), partial_summary(child_tail))
        }
        RunOutcome::VerifyFailed(_) => ("verify_failed".to_string(), partial_summary(child_tail)),
        RunOutcome::Handoff(_) => ("handoff".to_string(), partial_summary(child_tail)),
    }
}

/// The last non-empty assistant text the child's newest rows hold: the partial
/// result a non-final terminal leaves behind.
fn partial_summary(child_tail: &[houyicoder_context::SessionLogEntry]) -> String {
    last_assistant_text(child_tail).unwrap_or_default()
}

#[cfg(test)]
mod tests;
