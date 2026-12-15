//! The agent-spawn port. ToolCtx lives in the port layer and cannot
//! reference the engine's spawn request, which carries runner components
//! a tool cannot see, so the spawn contract stays neutral here: the
//! engine adapts these types to its full request and child handle.

use crate::tool::ToolCtx;
use houyicoder_async::PFut;
use houyicoder_context::SessionId;
use houyicoder_protocol::frontend::permission::AskReason;
use houyicoder_protocol::llm::Usage;
use houyicoder_protocol::telemetry::TraceParent;
#[cfg(test)]
use std::sync::Arc;

/// The running agent's identity, threaded through ToolCtx so the agent
/// tool can enforce the recursion guard and fork-recursion check without
/// holding the runner.
#[derive(Debug, Clone)]
pub struct AgentIdentity {
    pub subagent_type: Option<String>,
    /// 0 for a top-level agent; the agent tool passes depth+1 into the
    /// spawn so the guard caps nesting without trusting the caller's depth
    /// beyond the runtime that derives it from the session chain.
    pub depth: u32,
    pub parent_session_id: Option<String>,
}

impl AgentIdentity {
    /// The identity of a top-level runner: depth 0, no subagent type.
    pub fn top_level() -> Self {
        Self {
            subagent_type: None,
            depth: 0,
            parent_session_id: None,
        }
    }
}

/// The agent-facing spawn request, handed to the spawn handle. The
/// engine's full spawn request adds parent components a tool cannot see
/// (store, provider, tool registry, config); the handle impl supplies
/// those from its own state. Non-exhaustive because the agent tool's
/// schema grows over time; construct via new so a field added later does
/// new so a field added later does not break every call site.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SpawnArgs {
    pub subagent_type: String,
    pub prompt: String,
    /// Short summary for the durable spawn boundary in the parent log;
    /// replay reconstructs the spawn without the full prompt.
    pub prompt_summary: String,
    /// "none" for a fresh-context child, "worktree" for a per-child fence;
    /// the engine serializes its typed isolation to this string here.
    pub isolation: String,
    /// False runs the child in the foreground. True returns after startup and
    /// lets the child continue in the background.
    pub run_in_background: bool,
    /// A child session id to continue instead of starting a fresh child.
    ///
    /// The child's turns are already durable in its own log, so resuming
    /// appends to that conversation rather than replaying the work from the
    /// start. This is what makes an interrupted long delegation recoverable:
    /// without it the only option is to pay for the same tokens again.
    pub resume: Option<String>,
    /// A wall-clock ceiling for the child, in seconds. None uses the parent's
    /// policy. A delegation that never returns otherwise holds the parent's
    /// turn open with no way to reclaim it.
    pub timeout_secs: Option<u64>,
    /// The trace the parent turn is bound to, carried so an external child's
    /// outbound requests derive a child span under the same trace id. None on
    /// an untraced turn.
    pub trace: Option<TraceParent>,
}

impl SpawnArgs {
    /// Build a foreground, fresh-context spawn from the model fields.
    pub fn new(
        subagent_type: impl Into<String>,
        prompt: impl Into<String>,
        prompt_summary: impl Into<String>,
    ) -> Self {
        Self {
            subagent_type: subagent_type.into(),
            prompt: prompt.into(),
            prompt_summary: prompt_summary.into(),
            isolation: "none".to_string(),
            run_in_background: false,
            resume: None,
            timeout_secs: None,
            trace: None,
        }
    }
}

/// How a child came to run in the background.
///
/// Every variant leaves the caller without a terminal result, but they differ
/// in what the model must do next: the caller that asked for the background
/// already knows, while a delegation the host sent to the background has to be
/// told not to guess, and a reader's hand-over needs no instruction at all.
/// The entry names which happened instead of leaving a reader to infer it from
/// optional fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundLaunch {
    /// The caller asked for a background child up front.
    Requested,
    /// The reader handed a running foreground child to the background.
    HandedOver,
    /// A foreground delegation outlived its wait budget and was sent to the
    /// background; its ending arrives later as a notification.
    OutlivedWait,
}

/// The child reference returned by a spawn. Foreground outcomes include the
/// terminal result; background outcomes carry the child identity and which
/// background launch happened.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SpawnOutcome {
    pub child_session_id: String,
    /// Terminal status label (completed / max_turns / interrupted / ...).
    /// None when the child runs in the background.
    pub status: Option<String>,
    /// The child's final answer text (or last assistant text on a non-final
    /// terminal). For a background outcome this is None when the caller or the
    /// reader started the child, and the instruction the model must read when
    /// the child outlived its wait budget.
    pub summary: Option<String>,
    /// A pointer back to the child transcript (the child session id) for
    /// follow-up reads. None when the child was started in the background
    /// without a wait to leave behind.
    pub result_ref: Option<String>,
    /// The child's cumulative token usage. None for a background child.
    pub usage: Option<Usage>,
    /// How the child ended up in the background, when it did. None for a
    /// foreground outcome that carries a terminal result.
    pub background: Option<BackgroundLaunch>,
}

impl SpawnOutcome {
    /// Build an outcome for a foreground child that reached a terminal state.
    pub fn foreground(
        child_session_id: impl Into<String>,
        status: impl Into<String>,
        summary: impl Into<String>,
        usage: Usage,
    ) -> Self {
        let child = child_session_id.into();
        Self {
            result_ref: Some(child.clone()),
            child_session_id: child,
            status: Some(status.into()),
            summary: Some(summary.into()),
            usage: Some(usage),
            background: None,
        }
    }

    /// Build an outcome for a foreground child that reached a terminal state
    /// whose spend this envelope does not carry. Usage stays unknown rather
    /// than zero, so a reader that sums usage leaves this child out instead of
    /// counting it as free; the parent log's return may still record the
    /// figures a reader of the log can sum.
    pub fn foreground_without_usage(
        child_session_id: impl Into<String>,
        status: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        let child = child_session_id.into();
        Self {
            result_ref: Some(child.clone()),
            child_session_id: child,
            status: Some(status.into()),
            summary: Some(summary.into()),
            usage: None,
            background: None,
        }
    }

    /// Build an outcome after a background child starts because its caller
    /// asked for the background up front.
    pub fn background_started(child_session_id: impl Into<String>) -> Self {
        Self {
            child_session_id: child_session_id.into(),
            status: None,
            summary: None,
            result_ref: None,
            usage: None,
            background: Some(BackgroundLaunch::Requested),
        }
    }

    /// Build an outcome after the reader handed a running foreground child to
    /// the background. The child keeps running; its ending arrives later as a
    /// notification, and the model needs no instruction because the reader
    /// acted, not the delegation.
    pub fn background_handed_over(child_session_id: impl Into<String>) -> Self {
        Self {
            child_session_id: child_session_id.into(),
            status: None,
            summary: None,
            result_ref: None,
            usage: None,
            background: Some(BackgroundLaunch::HandedOver),
        }
    }

    /// Build an outcome after a foreground child held the turn past its wait
    /// budget and was sent to the background. The child keeps running; its
    /// ending arrives later as a notification. The summary carries the
    /// instruction the model reads so it does not guess work that has not
    /// finished.
    pub fn background_after_wait(child_session_id: impl Into<String>, wait_secs: u64) -> Self {
        let child = child_session_id.into();
        let summary = format!(
            "Subagent {child} exceeded the {wait_secs}s foreground wait and is now running in the \
             background (agentId: {child}). Do NOT fabricate or guess its findings; proceed with \
             independent work or inform the user, and you will receive a completion notification \
             when it finishes."
        );
        Self {
            child_session_id: child.clone(),
            status: None,
            summary: Some(summary),
            result_ref: Some(child),
            usage: None,
            background: Some(BackgroundLaunch::OutlivedWait),
        }
    }
}

/// Why a spawn was rejected, mirroring the engine's SpawnError but neutral
/// so the port does not depend on the engine crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnFailure {
    BudgetExceeded,
    CapabilityDenied,
    Recursive,
    FenceFail,
    /// A durable delegation boundary could not be written, so the spawn was
    /// refused instead of leaving a delegation the store cannot follow.
    BoundaryWriteFailed,
    /// The type is not registered when the runtime materializes the child.
    /// The tool surfaces it the same way as its own NotFound path.
    UnknownAgent,
    /// The concurrent-spawn cap and its bounded queue are saturated; the spawn
    /// is refused with backpressure so the model can re-queue it next turn.
    /// Distinct from BudgetExceeded (an economic refusal): this is a
    /// scheduling refusal, not a token-budget refusal.
    ConcurrencySaturated,
    /// A writer in the shared tree cannot run in the background: no caller
    /// sees its edits as they reach the tree, so it can race the parent and
    /// other children without anyone noticing the conflict. Refuse it so the
    /// model either starts it in the foreground or gives it a worktree.
    SharedTreeWriter,
    /// The host is shutting down and its completion gate has closed: the
    /// child would finish outside the shutdown join, so the spawn is refused
    /// rather than creating a delegation the release would not wait for.
    ShuttingDown,
    /// The background child's driver ended before it finished constructing the
    /// child, outside a shutdown — an internal failure (a construction panic),
    /// surfaced as a failed start rather than a false "host is shutting down".
    ConstructionFailed,
    /// The delegation exceeded the wall-clock ceiling its caller named. The
    /// child is cancelled the way a shutdown cancels it, so the fence is
    /// released rather than held by a run nobody is waiting for.
    TimedOut {
        secs: u64,
    },
    /// The session named for continuation cannot be resumed: it does not
    /// exist, it is not a delegation of this parent, or it is still running.
    /// A resume writes into an existing session, so an unproven target is
    /// refused before the spawn has any side effect.
    InvalidResumeTarget {
        reason: String,
    },
    /// An external ACP child could not be launched or driven: the program is
    /// missing, the handshake timed out, or the child exited before its
    /// prompt completed. The reason names which, so the model can retry with
    /// a fix or fall back to an in-process child.
    ExternalFailed {
        reason: String,
    },
}

/// The spawn port a tool calls through its ToolCtx. The engine (the runner
/// or a multi-agent runtime) implements it, adapting SpawnArgs to its full
/// spawn request and the child handle back to SpawnOutcome.
pub trait SpawnHandle: Send + Sync {
    /// Spawn a child agent; returns the child session id on success or a
    /// typed rejection the tool surfaces to the model.
    ///
    /// The per-call ToolCtx supplies the parent session id (the child log's
    /// parent), the parent's cancel token (a foreground child links it so a parent
    /// abort cancels the child), and the parent agent identity (the child's
    /// depth is parent + 1 for the recursion guard).
    ///
    /// Timing is part of the contract: with run_in_background false, spawn
    /// waits for the child's terminal state -- the caller then reads the
    /// child log by session id for status, summary, result ref, and usage.
    /// A foreground spawn may stop waiting before the child ends, either
    /// because the reader handed the child over or because the delegation
    /// outlived the wait budget; the outcome then names the child and which
    /// background launch happened, and the ending reaches the parent later as
    /// a pending notification on the next parent turn. With it true, spawn
    /// returns once the child is started, the same way. The engine keeps the
    /// runner and the child's cancel token in every case.
    fn spawn(&self, ctx: &ToolCtx, args: SpawnArgs)
    -> PFut<'_, Result<SpawnOutcome, SpawnFailure>>;

    /// Route a steering text into a running child's inbox. The child's drive
    /// loop drains it at the next turn boundary. The default returns Err (no
    /// multi-agent bus wired); a multi-agent runtime overrides it. Fire-and-
    /// forget from the caller's view — Err means the child has no inbox (not
    /// spawned with a bus, or already completed + unregistered).
    fn send_to_child_inbox(&self, _child_id: &str, _text: String) -> Result<(), String> {
        Err("no multi-agent bus wired".into())
    }

    /// Abort the viewed child's current turn without killing the run: the
    /// in-flight model fetch for this turn cancels, the drive loop appends
    /// an interrupt marker + starts the next turn with a fresh token. No-op
    /// when the child is between turns or has completed (no live turn
    /// token). The default returns false (no multi-agent runtime wired); a
    /// runtime with a child registry overrides it. Returns true when a live
    /// turn was aborted.
    fn cancel_child_turn(&self, _child_id: &str) -> bool {
        false
    }

    /// Kill a background (async) child: cancel its lifecycle token so the
    /// drive loop returns Interrupted (terminal), release the concurrency
    /// slot, + record the SubagentReturn boundary. Distinct from
    /// cancel_child_turn (per-turn, non-terminal — the run continues).
    /// The default returns false (no multi-agent runtime wired); a runtime
    /// with a child registry overrides it. Returns true when a live child
    /// was killed.
    fn kill_child(&self, _child_id: &str) -> bool {
        false
    }

    /// Hand a running foreground child to the background so the turn that
    /// spawned it stops waiting.
    ///
    /// The child keeps running and its ending reaches the parent as a
    /// notification, exactly as if it had been started in the background. The
    /// default returns false (no multi-agent runtime attached, or nothing to
    /// promote); a runtime with a child registry overrides it, refusing when
    /// no notification channel is wired, because the hand-over's promise is
    /// that an ending still arrives. Returns true when a live foreground
    /// child was handed over.
    fn background_child(&self, _child_id: &str) -> bool {
        false
    }

    /// Kill every live background child at once: cancel each lifecycle
    /// token so the drive loops return Interrupted (terminal). The fleet
    /// strip drops each as its completion publishes. The default returns 0
    /// (no multi-agent runtime wired); a runtime with a child registry
    /// overrides it. Returns the count of live children killed.
    fn kill_all_children(&self) -> usize {
        0
    }

    /// Cancel every live child and join each detached background driver to
    /// completion, resolving only after every child has run its finalize
    /// tail (the SubagentReturn boundary and any worktree cleanup) into the
    /// parent log. A stop request is not completion: the host calls this
    /// before it releases the session write lock so a child driver still
    /// flushing cannot race the lock drop. The default resolves immediately
    /// (no multi-agent runtime wired).
    fn join_children(&self) -> PFut<'_, ()> {
        Box::pin(async {})
    }

    /// First-party spawn: a service/hook-layer caller spawns a child without
    /// going through the model's agent tool. The hook name stamps the durable
    /// SubagentSpawn boundary (trigger_source = system:{hook}) so a replay
    /// distinguishes a flow-driven spawn from a model delegation. The child
    /// runs the same spawn pipeline as the model path, so a system trigger
    /// introduces no new bypass: the tool-set narrowing (the disallowed
    /// list) applies the same way. Note the capability-token intersection is
    /// not yet wired on either path — a separate task — so neither path
    /// enforces a permission-mode intersection yet.
    ///
    /// The default returns Err (the runtime does not expose first-party
    /// spawn); a multi-agent runtime overrides it. v0 limits: the caller
    /// must be the root session (a system spawn from a nested context would
    /// reset the recursion counter, since the entry has no parent depth); a
    /// system-trigger spawn does not fire SubagentStart/Stop hooks (no
    /// per-call hook-fire seam from a non-tool caller); the first real
    /// consumer wires those.
    fn spawn_system(
        &self,
        _parent_sid: SessionId,
        _hook: &str,
        _args: SpawnArgs,
    ) -> PFut<'_, Result<SpawnOutcome, SpawnFailure>> {
        Box::pin(async { Err(SpawnFailure::Recursive) })
    }

    /// Reconcile delegation boundaries left open by a host restart: for every
    /// spawn record in the parent log whose return has not landed and whose
    /// child is not still running, write the missing return, plus the record
    /// the model reads — the answer to its still-unanswered delegation call,
    /// or the completion notice a live ending would have queued — so the work
    /// can continue under the same child id. The parent context and the fleet
    /// list then hold no dangling delegation.
    ///
    /// Runs at the entry of a parent turn and of a resumed turn, before the
    /// user input and the approval state are read, so the reconciled log is
    /// what the model sees. A runtime serves one parent session, so one
    /// completed pass per runtime suffices: the implementation latches after
    /// its first pass that wrote every boundary, and retries on the next
    /// entry after a pass that failed. The default is a no-op (no multi-agent
    /// runtime attached).
    fn reconcile_orphans(&self, _parent_sid: SessionId) -> PFut<'_, ()> {
        Box::pin(async {})
    }

    /// Take the child permission asks that arrived while no client was
    /// connected, so a reconnecting serve loop re-emits them as cards.
    fn take_pending_child_permissions(&self) -> Vec<PendingChildPermission> {
        Vec::new()
    }

    /// List every child the parent session delegates to, running and
    /// finished. A finished child folds out of the durable parent log, so the
    /// list serves the model's view of its fleet in one call rather than
    /// making it guess from remembered spawn results. The default returns
    /// empty (no multi-agent runtime wired).
    fn list_children(&self, _parent_sid: SessionId) -> PFut<'_, Vec<ChildTaskSummary>> {
        Box::pin(async { Vec::new() })
    }

    /// Read one child's output through a character window. The status names
    /// the child's current state, the summary carries its latest result, and
    /// the text is the child's assistant output sliced to offset and limit —
    /// so a caller pages through a long result instead of receiving it whole.
    /// None starts at the child's latest turn; Some(0) starts at the
    /// beginning of its transcript. The default returns an Err (no
    /// multi-agent runtime wired).
    fn child_output(
        &self,
        _parent_sid: SessionId,
        _child_id: &str,
        _offset: Option<usize>,
        _limit: usize,
    ) -> PFut<'_, Result<ChildOutputView, String>> {
        Box::pin(async { Err("no multi-agent runtime wired".into()) })
    }
}

/// One child's row for the fleet list: identity, state, and the progress
/// figures a caller needs to decide what to do next.
#[derive(Debug, Clone)]
pub struct ChildTaskSummary {
    pub child_session_id: String,
    pub subagent_type: String,
    /// A one-line description of the work the child was given.
    pub description: String,
    /// "running", or the child's terminal status string.
    pub status: String,
    /// Turns the child has completed, from its durable log.
    pub turn_count: u64,
    /// Wall-clock ms since the child was spawned, or its run span when it
    /// finished.
    pub elapsed_ms: u64,
}

/// One child's output view for a paged read.
#[derive(Debug, Clone)]
pub struct ChildOutputView {
    pub child_session_id: String,
    /// "running", or the child's terminal status string.
    pub status: String,
    /// The child's latest result summary when it has one.
    pub summary: Option<String>,
    /// The slice of the child's assistant output this window holds.
    pub text: String,
    /// Total characters the full output holds, so a caller knows when it
    /// has read to the end.
    pub total_chars: usize,
    /// The offset this window started at.
    pub offset: usize,
}

/// A child permission ask parked while no client was connected. A
/// reconnecting serve loop re-emits each as an approval card.
#[derive(Clone)]
pub struct PendingChildPermission {
    pub child_id: String,
    pub subagent_type: String,
    pub call_id: String,
    pub tool: String,
    pub input: serde_json::Value,
    pub reason: Option<AskReason>,
}

#[cfg(test)]
mod tests;
