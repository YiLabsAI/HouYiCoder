//! agent::runner — the spine: the single-agent tool-use loop.
//!
//! The loop holds no in-memory message buffer; the durable session log is the
//! buffer, re-assembled into model input each turn. Stateless provider (full
//! history each call) keeps replay server-safe, so Retry only vetoes transient
//! provider errors. Tool dispatch is sequential with a partition-by-safety
//! batch for concurrency-safe calls; handoff is terminal. The store is held
//! behind an Arc<dyn SessionLog> so callers sharing the runner can replay
//! events for a live transcript view while a run is in flight.

pub(crate) mod append;
mod builder;
pub(crate) mod compaction;
pub(crate) mod context;
mod exports;
pub(crate) mod hook;
pub mod inference;
pub mod memory;
pub mod multi_agent;
pub(crate) mod skill;
pub(crate) mod status;
pub(crate) mod tools;
pub(crate) mod turn;
pub mod worktree;

pub(crate) use append::reducer;
pub(crate) use compaction::{backbone, manifest};
pub(crate) use context::prompt::cache::PromptHash;
pub(crate) use context::{cache_liveness, cas_views, prompt, selection, turn_group};
pub use inference::{effort, model_window};
pub use memory::{auto_dream, extract, extractor};
pub(crate) use memory::{extraction_window, fact, reward_snapshot};
pub(crate) use skill::{
    body as skill_body, conditional_activation, hooks as skill_hooks, reload as skill_reload,
    slash as skill_slash,
};
pub(crate) use status::{obs_wire, redundancy};
pub(crate) use tools::{diff, registry as tool};
pub(crate) use turn::incomplete_tasks::ChecklistReminder;
pub(crate) use turn::{
    direct_shell, fallback, incomplete_tasks, input_queue, outcome_counts, resolve, result, step,
    thinking, truncation, user_turn, verify,
};
pub use worktree::{controller as worktree_controller, git_safety, session as worktree_session};

pub use effort::{
    ModelCatalogResolver, apply_effort_settings, effort_default_for, resolve_applied_effort,
};
pub use exports::{
    ApprovalDecision, ApprovalRequest, AskUserQuestionTool, AssembledContext, BackboneDerivation,
    BashTool, CategoryBreakdown, CombinedVerdict, CommandHook, CompactBackbone, CompactionOutcome,
    CompressPolicy, ConditionalActivation, ConditionalSkillActivator, ConflictRate,
    ContextBreakdown, ContextBuilder, ContextMeasurement, ConversationSearchTool, DelegationTool,
    EditTool, EnterWorktreeTool, ExitWorktreeTool, GitWorkspaceProbe, GlobTool, GrepTool, GridCell,
    HeuristicSummarizer, Hook, HookContext, HookEntry, HookError, HookEvent, HookId, HookPayload,
    HookPolicy, HookRegistry, HookSource, HookVerdict, HotPathReducer, LlmSummarizer,
    ManifestBuild, MemoryArchiveTool, MemoryDeleteTool, MemoryDemoteTool, MemoryGateState,
    MemoryGates, MemoryPromoteTool, MemoryReadTool, MemoryRuntime, MemorySearchTool,
    MemoryWriteTool, MultiEditTool, NextStep, RECAP_INPUT_TOKENS, RECAP_MESSAGE_LIMIT, ReadTool,
    RecapWindowSkip, RecordedCompaction, ReduceCtx, ReducedOutput, Section, SectionKind,
    SendMessageTool, SessionResultCatalog, SkillHookRegistrar, SkillReloadGuard, SkillTool,
    StatusSnapshot, StubTool, StubWorkspaceProbe, SummarizeError, Summarizer, SummarizerSpend,
    SummaryOutcome, SystemPrompt, TaskListTool, TaskOutputTool, TaskStopTool, TodoItem, TodoStatus,
    TodoWriteTool, Tokenizer, ToolOutputReducer, ToolRegistry, ToolResult, ToolSource, TrustLevel,
    TurnOutcome, UsageAccumulator, VerifyFailure, VerifyGate, WebFetchTool, WorkspaceProbe,
    WorktreeController, WriteTool, apply_manifest, assemble_model_input, bound_child_summary,
    build_grid, build_hook_fire, build_manifest, build_recap_input, combine_verdicts,
    derive_backbone, extraction_prompt, merge_summary, never_worse, parse_event,
    render_backbone_block, render_child_memory, thinking_brief, unified_diff,
};
pub use inference::{InferenceConfig, RequestInferenceConfig};

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32};
use std::sync::{Arc, Mutex, RwLock};

use tokio_util::sync::CancellationToken;

use houyicoder_api::agent_event::AgentEventHandlers;
use houyicoder_api::provider::ModelProvider;
use houyicoder_api::result_catalog::ResultCatalog;
use houyicoder_context::{EventId, SessionDescriptorStore, SessionId};
use houyicoder_protocol::frontend::model::{ModelChoice, SpeedMode};
use houyicoder_protocol::llm::CompletionResponse;
use houyicoder_protocol::llm::Usage;
use houyicoder_protocol::telemetry::TraceParent;
use houyicoder_resilience::resource_breaker::ResourceBreaker;

use status::SharedUsage;

use append::PromptRecorder;
use append::cache_break::CacheBreakBaseline;
use append::new_event;
use fallback::FallbackToolOutcome;
use multi_agent::bus_types::BusMessage;
use user_turn::UserTurn;

pub mod runner_config;
use runner_config::RunnerConfig;

use crate::snapshot::SnapshotStore;
use crate::snapshot::UndoStack;
pub use direct_shell::DirectShellError;
use houyicoder_api::background::BackgroundTaskControl;
use houyicoder_api::cache_policy::CachePolicyProvider;
use houyicoder_api::cost_model::CostModelProvider;
use houyicoder_api::sandbox::SandboxSession;
use houyicoder_api::session::SessionLog;
use houyicoder_api::skill::SkillRegistry;
use houyicoder_api::skill::grant::SkillGrantStore;
use houyicoder_api::spawn::AgentIdentity;
use houyicoder_api::spawn::SpawnHandle;
pub use result::{RunError, RunOutcome, RunResult};
use std::path::Path;
use tokio::sync::mpsc::UnboundedReceiver;

/// The single-agent tool-use loop. Owns a SessionStore (lossless event log),
/// a ModelProvider (LLM seam), and a ToolRegistry. run drives the loop to
/// completion or interruption; resume continues after a caller resolves
/// approval requests. The store is held behind an Arc so callers that share
/// the runner (a TUI host) can clone the handle and replay events for a live
/// transcript view while a run is in flight.
pub struct Runner {
    store: Arc<dyn SessionLog>,
    provider: Arc<dyn ModelProvider>,
    tools: ToolRegistry,
    config: RunnerConfig,
    /// The atomic inference state: model id, effort and speed tier under one
    /// lock so a switch swaps the whole config and a request reads one
    /// snapshot. The selection intent is stored here, not derived from id
    /// equality (an explicit pick of the default id stays Explicit).
    inference: Arc<RwLock<inference::InferenceConfig>>,
    /// Optional catalog resolver (the composition root wires an impl backed
    /// by the loaded ModelSection): the catalog-side effort, window, output
    /// cap and Fast tiers. None on the stub path; the chains then stop at
    /// the in-session pick + built-in default.
    catalog_resolver: Option<Arc<dyn ModelCatalogResolver>>,
    /// Composes the assembled context per turn: the assembled system prompt +
    /// the assembled message history. The loop calls build_for_turn() each
    /// turn so the assembled context and the /context breakdown share one
    /// source.
    context_builder: ContextBuilder,
    /// Optional handlers grouped by event domain. The runner remains
    /// independent of frontend and multi-agent delivery concerns.
    events: AgentEventHandlers,
    /// Bus inbox receiver for a spawned child: the parent publishes
    /// BusMessage::Inbox texts and the drive loop drains them at each turn
    /// boundary, appending each as a user message before the next model
    /// call. None for the top-level runner (no bus steering).
    inbox: Mutex<Option<UnboundedReceiver<BusMessage>>>,
    /// Startup warnings (bad settings fields, network policy typos) queued
    /// for the host to surface as initial transcript system lines. The
    /// composition root collects these during build; the host drains them at
    /// pair time + pushes them synchronously so they land before any run
    /// output (no async-sink race with test assertions).
    startup_warnings: Mutex<Vec<String>>,
    /// Optional aggregate resource breaker shared with the sandbox. Attached at
    /// the composition root so status reads the same breaker the sandbox
    /// enforces against; enforcement stays in the sandbox (the runner never
    /// calls try_acquire), this field is read-only for status reporting. None
    /// when no breaker is configured (tests, the stub path).
    breaker: Option<Arc<ResourceBreaker>>,
    /// Shared cumulative usage accumulator across runs on this runner. The drive
    /// loop writes per-turn; status_snapshot reads it for /context + /compact.
    /// Reset on a new session by the host calling reset_usage.
    usage: SharedUsage,
    /// A ceiling on the run's cumulative token spend. None (the default) leaves
    /// the run unbounded; a set value stops the loop before the next model call
    /// once the run's usage reaches it, surfacing BudgetExceeded with the
    /// spent total and the limit. No composition root sets this yet; the load
    /// experiment picks the number, after which a root wires it from
    /// configured window space.
    run_budget: Option<u64>,
    /// Shared observability log (thin aggregator: tool stats / cost / per-turn
    /// delta); tracks the usage field's shared-mutex shape.
    observability: obs_wire::SharedObservability,
    /// The W3C trace the running turn is bound to, set by the host before a
    /// traced turn and cleared when it ends. A tool dispatch reads it to build
    /// its ToolCtx, so a southbound request derives a child span under the
    /// same trace id. Guarded by a std Mutex, held only for the set/read.
    turn_trace: Mutex<Option<TraceParent>>,
    /// The active run's cancellation token, set by run()/resume() and dropped
    /// when the run returns. abort() cancels it so the in-flight stream loop
    /// flushes partial text + reconciles orphan tool results. Guarded by a
    /// std Mutex (held only for the brief set/read at run start + abort).
    cancel: Mutex<Option<CancellationToken>>,
    aborted: AtomicBool,
    paused: AtomicBool,
    /// Whether a call that drives this runner is in flight: a model run, a
    /// resume, or a user shell command. All three write the cancel slot and
    /// the transcript, so a second entry is refused rather than allowed to
    /// take the slot and leave the running call unstoppable.
    drive_active: AtomicBool,
    /// The active turn's cancellation token, set at each turn start and
    /// cleared when the turn ends. A per-turn abort (the viewed-child Esc
    /// path) cancels it so the in-flight model fetch aborts without killing
    /// the run. Distinct from the cancel field (the lifecycle token,
    /// terminal). Guarded by a std Mutex.
    turn_cancel: Mutex<Option<CancellationToken>>,
    /// The current user turn's budget and measured work, guarded by a std
    /// Mutex. Reset at every turn start, so a turn's record reports the work
    /// its own legs did rather than an earlier turn's.
    user_turn: Mutex<UserTurn>,
    /// Optional post-run verification gate. When set, after a run reaches
    /// FinalOutput the runner calls verify before returning. A failed verify
    /// surfaces RunOutcome::VerifyFailed instead of FinalOutput so the caller
    /// can re-prompt the model; a stop read before or during the gate ends the
    /// run as interrupted instead, outranking the verdict. None means no gate,
    /// FinalOutput passes through.
    verify_gate: Option<Arc<dyn VerifyGate>>,
    /// The undo stack + snapshot store for recoverable destructive ops.
    /// Shared with the BashTool, which pushes; a restore pops the newest
    /// entry.
    undo_stack: Option<Arc<Mutex<UndoStack>>>,
    snapshot_store: Option<Arc<SnapshotStore>>,
    /// Snapshot retention TTL in seconds; prune_snapshots drops older entries.
    snapshot_ttl_secs: u64,
    /// Snapshot store size cap in bytes; prune_snapshots enforces it.
    snapshot_size_cap_bytes: u64,
    /// The summarizer for the Compress stage. Defaults to HeuristicSummarizer
    /// (no LLM dependency, used in tests); production shares the composition
    /// root's LlmSummarizer, which a delegated child compresses its log with too.
    summarizer: Arc<dyn manifest::Summarizer>,
    /// The cohesive owner of memory state and operations: provider handle,
    /// feature gates, background processes (extractor + dream), and all
    /// memory query/mutation operations. Constructed by the composition root
    /// and installed via install_memory.
    memory: memory::MemoryRuntime,
    /// Records each durable user input's task statement on the session
    /// descriptor, where the append result is known: a queued input the user
    /// withdraws never writes a prompt, and the rejection path that skips the
    /// append writes none either. None until a caller installs one; the
    /// composition root and the tests that exercise recording install the
    /// store the descriptor was materialized through.
    prompt_recorder: Option<PromptRecorder>,
    /// Optional skill registry. When configured, the turn-entry step appends a
    /// skill-discovery listing attachment (descriptions only — the Skill
    /// tool loads bodies on demand). None in tests and the pure-stub path
    /// (no skill discovery).
    skill_registry: Option<Arc<dyn SkillRegistry>>,
    /// Optional sandbox session, shared with the BashTool so the @skill:
    /// path (skill_slash) can grant the same entitlements the Skill tool
    /// grants (app-launch + extra mach services). None in tests / no-sandbox.
    sandbox_session: Option<Arc<dyn SandboxSession>>,
    /// The managed-worktree controller, shared with the enter and exit tools
    /// and with every connection that serves this session. A terminal acts on
    /// a worktree through it rather than asking the model to, and a session
    /// that reattaches reaches the same trees it previewed. None outside a
    /// repository or without isolation, where no worktree can be managed.
    worktree_controller: Option<Arc<WorktreeController>>,
    /// Per-skill sandbox grant store (user-scope, not in repo). When configured,
    /// grants for a skill merge with its frontmatter declaration on invoke.
    skill_grants: Option<Arc<SkillGrantStore>>,
    /// The skill whose entitlements are active for the current run. Shared
    /// with the SkillTool so both invocation paths can set it. Read by the
    /// post-bash-failure approval to attribute discovered services.
    active_skill: Arc<Mutex<Option<String>>>,
    /// Optional hook registry. When configured, the runner fires PreToolUse
    /// before each tool execution and PostToolUse / PostToolUseFailure
    /// after, combining the verdicts (Deny blocks, Feedback surfaces a
    /// self-correction signal, Observe logs, Trigger fires downstream, Allow
    /// proceeds). None means no hooks fire at runtime. See hook_pipeline.rs.
    hooks: Option<Arc<HookRegistry>>,
    /// Optional skill-hook registrar. When configured, invoking a skill (via the
    /// Skill tool or the slash dispatch) registers its frontmatter hooks into
    /// the session hook registry. Holds a live workspace-trust ref so a
    /// Project or Local source fails closed before registration under an
    /// untrusted workspace. None in tests and the pure-stub path.
    registrar: Option<Arc<SkillHookRegistrar>>,
    /// Paths-gated skill activator; file-touch tools activate, the listing
    /// filters by its active set. None when the feature is off.
    conditional: Option<Arc<dyn ConditionalSkillActivator>>,
    /// Hot-reload driver lifetime guard. Held (never read) so a watcher +
    /// thread constructed at the composition root lives as long as the
    /// runner and is torn down with it; dropping it stops the watcher. None
    /// without a hot-reload driver.
    skill_reloader: Option<Arc<dyn SkillReloadGuard>>,
    /// Prompt-cache breakpoint policy. Decides where to carve a stable prefix
    /// for reuse; providers lower each protocol kind to their own format.
    /// Defaults to the Auto
    /// three-breakpoint set; a provider with no cache support swaps NoCachePolicy.
    cache_policy: Arc<dyn CachePolicyProvider>,
    /// Per-provider token-cost model. Drives the economy-driven compaction
    /// gate (projected cache savings vs rewrite + summarizer cost). Defaults
    /// to the Anthropic-pricing rates; a multi-provider runtime swaps per
    /// active provider.
    cost_model: Arc<dyn CostModelProvider>,
    /// Recall meter: counts conversation_search matches that landed in the
    /// folded (Summarized) span since the last compaction. The conversation
    /// recall tool bumps it; run_compaction snapshots + resets it to
    /// compute a recall rate (recalls / folded count) for the compaction
    /// report. Shared (Arc) so the tool + the compaction path share one
    /// counter across the session. A fresh meter starts at 0 (no recalls).
    recall_meter: Arc<AtomicU32>,
    /// Optional workspace probe for the re-derivable compaction backbone's
    /// derivation watermark (git rev + dirty-tree hash). None in tests + the
    /// pure-stub path; the composition root wires a GitWorkspaceProbe sharing
    /// the cwd handle so worktree switches propagate. None ⇒ the backbone
    /// runs the log-rederivable layer only (the watermark fields are None).
    workspace_probe: Option<Arc<dyn backbone::WorkspaceProbe>>,
    /// Auto-compact suppression level (a CompactionSuppression as u8). Set by
    /// a deterministic compact failure, read by the pre-flight economy gate;
    /// manual /compact bypasses it. Turn-level clears at turn start.
    compaction_suppression: AtomicU8,
    /// Cached-prefix liveness + per-block stable retention decisions; shared
    /// with the ContextBuilder (see cache_liveness).
    cached_prefix: Arc<cache_liveness::CachedPrefixState>,
    /// The forms each assembly carried from the block store. The retention
    /// policy reports them here and the runner drains them into the session
    /// log once the turn's usage lands.
    cas_views: Arc<cas_views::CasViewState>,
    /// The index the search tool answers from, shared with the host so the
    /// context view reports the same index the tool serves. None when the
    /// host serves no stored-result requests.
    result_catalog: Option<Arc<dyn ResultCatalog>>,
    /// Consecutive transient auto-compaction failures. Repeated failures
    /// become sticky to stop retry churn. Reset by success or budget changes.
    compaction_transient_failures: AtomicU32,
    /// Previous call's input and cache-read baseline for break detection.
    cache_break_baseline: Mutex<CacheBreakBaseline>,
    /// Flag: compaction ran since the previous provider response.
    cache_compact_flag: AtomicBool,
    /// Flag: model switched since the previous provider response.
    cache_model_switch_flag: AtomicBool,
    /// The cached prefix the previous response was served against, and when
    /// that response landed. A break compares against it to name which half of
    /// the prefix moved, and whether the gap alone explains the miss.
    cache_prev_prefix: Mutex<Option<(PromptHash, u64)>>,
    /// The model id the previous request ran on. The request boundary
    /// compares it against the live config to decide whether a switch's
    /// cache side effects fire now — not when the pick arrived.
    last_request_model: Mutex<Option<String>>,
    /// Optional tool-output reducer; the isolate stage reduces a large tool
    /// result before serving it.
    reducer: Option<Arc<dyn reducer::ToolOutputReducer>>,
    /// Mid-turn user interjections plus the identities the drive loop
    /// committed at a turn boundary, so the frontend can drop exact items
    /// from its mirror. Single source of truth on the host; the frontend
    /// keeps only a derived copy.
    input_queue: input_queue::InputQueue,
    /// Lower-priority background notifications from a finished subagent or
    /// command. Drained only after input_queue is empty, so user input never
    /// starves. std Mutex: drain is non-blocking, no await under the lock.
    /// Each transition is stamped so a consumer can drop an out-of-order one.
    queued_notifications: Mutex<input_queue::NotificationQueue>,
    /// Redundant-call detector — a harness self-evolution observer,
    /// independent of the user hook registry (which early-returns when no
    /// hooks are configured). check_batch runs before run_pre_tool_use_gate
    /// (resolve_turn); record runs next to fire_post_tool_use. Held behind a
    /// std Mutex, brief pure compute, no await in the lock.
    redundancy: Mutex<redundancy::RedundancyTracker>,
    /// Agent types deny rules block, threaded into every ToolCtx so the
    /// agent tool can tell a denial from an unknown type. Set once at the
    /// composition root (where permission rules live); empty by default.
    denied_agents: Arc<HashSet<String>>,
    /// Spawn port + identity the dispatch threads into the agent tool's ctx.
    spawn_handle: Option<Arc<dyn SpawnHandle>>,
    /// The port the task-stop tool uses to end a background command this
    /// session started; threaded into the dispatch ctx the way the delegation port
    /// is. None when the session has no background registry.
    background_tasks: Option<Arc<dyn BackgroundTaskControl>>,
    agent_identity: AgentIdentity,
}

impl Runner {
    /// Construct a runner over the given store, provider, tools, and config.
    /// The store is wrapped in an Arc internally; use store() to get a shared
    /// handle back for side-channel replay reads. No breaker is attached;
    /// /sandbox + /status report None for breaker state. Use with_breaker at
    /// the composition root to share the sandbox's breaker for status.
    /// A shared handle to the session store. Clone it to replay events from a
    /// side channel (the TUI host does this after each run to refresh the
    /// transcript view from real SessionLogEntries).
    pub fn store(&self) -> Arc<dyn SessionLog> {
        self.store.clone()
    }

    /// The descriptor store prompts are recorded through, when the composition
    /// installed one. Every other writer of the same session's descriptor
    /// must share this instance: the read-modify-write lock lives in the
    /// store, so a second instance over the same root lets an interleaved
    /// rename and prompt record revert each other's field.
    pub fn descriptor_store(&self) -> Option<Arc<dyn SessionDescriptorStore>> {
        self.prompt_recorder.as_ref().map(PromptRecorder::store)
    }

    /// Wait until the descriptor writes a user input started have finished.
    /// Neither the turn nor the append waits for them, so a caller that reads
    /// the descriptor right after appending, with no later ordering of its
    /// own, waits here first.
    pub async fn flush_prompt_writes(&self) {
        if let Some(recorder) = self.prompt_recorder.as_ref() {
            recorder.wait().await;
        }
    }

    /// The skill registry, when configured. The approval path reads it to detect
    /// when a Bash command runs a skill-directory script so the prompt can
    /// show what would execute. None on the pure-stub path (no discovery).
    pub fn skill_registry(&self) -> Option<&Arc<dyn SkillRegistry>> {
        self.skill_registry.as_ref()
    }

    /// Install the shared sandbox session so the @skill: slash path can
    /// grant entitlements the Skill tool grants. None in tests.
    pub fn with_sandbox_session(mut self, session: Option<Arc<dyn SandboxSession>>) -> Self {
        self.sandbox_session = session;
        self
    }

    /// The sandbox session shared by tools and reconnecting service hosts.
    pub fn sandbox_session(&self) -> Option<Arc<dyn SandboxSession>> {
        self.sandbox_session.clone()
    }

    /// Install the managed-worktree controller, so a connection can act on a
    /// worktree without a model turn.
    pub fn with_worktree_controller(mut self, controller: Option<Arc<WorktreeController>>) -> Self {
        self.worktree_controller = controller;
        self
    }

    /// The managed-worktree controller, or None when this session manages no
    /// worktrees.
    pub fn worktree_controller(&self) -> Option<Arc<WorktreeController>> {
        self.worktree_controller.clone()
    }

    /// Install the per-skill grant store.
    pub fn with_skill_grants(mut self, grants: Option<Arc<SkillGrantStore>>) -> Self {
        self.skill_grants = grants;
        self
    }

    /// Record the skill whose entitlements are active. Each invocation
    /// overwrites the previous one.
    pub(crate) fn set_active_skill(&self, name: &str) {
        *self.active_skill.lock().expect("active_skill lock") = Some(name.to_string());
    }

    /// The active skill name, if any. Peek, not take: the cell must survive
    /// across turns so a later failing bash attributes to the skill that
    /// was invoked. The next skill invocation overwrites it.
    pub(crate) fn active_skill(&self) -> Option<String> {
        self.active_skill.lock().expect("active_skill lock").clone()
    }

    /// Override the active-skill cell with one shared with the SkillTool.
    pub fn with_active_skill(mut self, cell: Arc<Mutex<Option<String>>>) -> Self {
        self.active_skill = cell;
        self
    }

    /// The dream's cross-session scan root, or None when in-memory.
    pub fn dream_session_log_root(&self) -> Option<&Path> {
        self.memory.dream_session_log_root()
    }

    /// Cancel the memory pipeline's shutdown token so active network calls
    /// stop immediately rather than waiting out the join budget.
    pub fn shutdown_memory(&self) {
        self.memory.shutdown();
    }

    /// Last message id the extraction consumed or was seeded to, else None.
    pub fn extractor_cursor(&self) -> Option<EventId> {
        self.memory.extractor_cursor()
    }

    /// Set the denied-agent set the agent tool reads at resolve time.
    pub fn with_denied_agents(mut self, denied: Arc<HashSet<String>>) -> Self {
        self.denied_agents = denied;
        self
    }

    /// Return whether compaction uses the model-backed summarizer.
    pub fn summarizer_is_llm(&self) -> bool {
        self.summarizer
            .as_any()
            .downcast_ref::<compaction::LlmSummarizer>()
            .is_some()
    }

    /// The loop body. turn is the model-call count before this invocation
    /// (0 for run, prior count for resume) so max_turns is cumulative.
    async fn drive_loop(
        &self,
        session: SessionId,
        turn: u32,
        usage: Usage,
        token: &CancellationToken,
    ) -> Result<RunResult, RunError> {
        // Finalize the injection buffer at the loop exit (single point; every
        // caller covered). Pre-loop returns in resume skip this (low severity).
        let result = self.drive_loop_inner(session, turn, usage, token).await;
        // The turn has reached a terminal outcome (not paused on approval),
        // so a background selection still running can only append an orphan
        // recall event. Drop it.
        if !matches!(&result, Ok(run) if matches!(run.outcome, RunOutcome::Interruption(_))) {
            self.memory.cancel_recall(session);
        }
        self.finalize_input_buffer(&result);
        result
    }

    /// A per-run token budget stops the loop before the next model call once
    /// the run's cumulative spend reaches the ceiling, so a runaway turn does
    /// not bill past it. Unconfigured (None) leaves the run unbounded. The run
    /// total is the usage the drive loop folds each call into, scoped to this
    /// run and reset when the host starts a new one, so one run's spend never
    /// pre-blocks the next. Returns the BudgetExceeded result when the budget
    /// is spent, else None to continue the loop.
    fn check_run_budget(&self, turns: u32, usage: &Usage) -> Option<RunResult> {
        let limit = self.run_budget?;
        let spent = u64::from(usage.total_tokens);
        (spent >= limit).then(|| RunResult {
            outcome: RunOutcome::BudgetExceeded { spent, limit },
            turns,
            usage: usage.clone(),
        })
    }

    async fn drive_loop_inner(
        &self,
        session: SessionId,
        mut turn: u32,
        mut usage: Usage,
        token: &CancellationToken,
    ) -> Result<RunResult, RunError> {
        let mut next_step = NextStep::RunAgain;
        let mut todo_continuations = 0u32;
        let mut reminder = ChecklistReminder::new();
        loop {
            match next_step {
                NextStep::RunAgain => {
                    turn += 1;
                    let Some(limit) = self.advance_turn_budget() else {
                        return Ok(RunResult {
                            outcome: RunOutcome::MaxTurnsReached { turns: turn - 1 },
                            turns: turn - 1,
                            usage,
                        });
                    };
                    if !self.is_wrapping_up()
                        && let Some(budgeted) = self.check_run_budget(turn - 1, &usage)
                    {
                        return Ok(budgeted);
                    }
                    if self.drain_turn_boundary(session).await? {
                        todo_continuations = 0;
                    }
                    let turn_token = token.child_token();
                    self.set_turn_cancel(Some(turn_token.clone()));
                    let called = self
                        .model_call_stream(session, turn, limit, token, &turn_token)
                        .await?;
                    self.record_call_usage(called.usage.as_ref(), &mut usage);
                    if let Some(ended) = self.silent_outcome(called.silent, turn, &usage) {
                        return Ok(ended);
                    }
                    let malformed_notice = called.malformed_notice;
                    let response = match called.response {
                        Some(r) => r,
                        None if token.is_cancelled() => {
                            self.set_turn_cancel(None);
                            self.reconcile_tool_results(session).await?;
                            return Ok(RunResult {
                                outcome: RunOutcome::Interrupted("interrupted by user".to_string()),
                                turns: turn,
                                usage,
                            });
                        }
                        None => {
                            self.set_turn_cancel(None);
                            self.append_turn_interrupted(session).await?;
                            next_step = NextStep::RunAgain;
                            continue;
                        }
                    };
                    let resolved = self.resolve_turn(session, &response, &turn_token).await;
                    self.set_turn_cancel(None);
                    next_step = resolved?;
                    if let Some(notice) = malformed_notice {
                        next_step = self
                            .deliver_malformed_notice(session, notice, next_step)
                            .await?;
                    }
                    if matches!(next_step, NextStep::RunAgain) {
                        if token.is_cancelled() {
                            return self.interrupted_at_boundary(session, turn, usage).await;
                        }
                        append::emit_turn_progress(&self.events, &response, turn, &usage);
                        self.maybe_remind_checklist(session, turn, &mut reminder, &response)
                            .await?;
                    }
                }
                NextStep::FinalOutput(text) => {
                    if !self.is_wrapping_up()
                        && let Some(continued) = self
                            .try_continue_incomplete(session, turn, &mut todo_continuations, token)
                            .await?
                    {
                        next_step = continued;
                        continue;
                    }
                    return self
                        .complete_final_output(session, turn, usage, text, token)
                        .await;
                }
                NextStep::Handoff(agent) => {
                    return Ok(RunResult {
                        outcome: RunOutcome::Handoff(agent),
                        turns: turn,
                        usage,
                    });
                }
                NextStep::Interruption(approvals) => {
                    self.mark_paused();
                    return Ok(RunResult {
                        outcome: RunOutcome::Interruption(approvals),
                        turns: turn,
                        usage,
                    });
                }
            }
        }
    }

    /// End a turn that background endings opened and that answered nothing
    /// needs saying. It stops before the epilogue a spoken reply pays for: no
    /// unfinished-work nudge, no answer check, and no memory pass over a turn
    /// that changed nothing. None when the call was not silent.
    fn silent_outcome(&self, silent: bool, turn: u32, usage: &Usage) -> Option<RunResult> {
        if !silent {
            return None;
        }
        self.set_turn_cancel(None);
        tracing::info!(turn, "notification turn ended silently");
        Some(RunResult {
            outcome: RunOutcome::FinalOutput(String::new()),
            turns: turn,
            usage: usage.clone(),
        })
    }

    async fn try_continue_incomplete(
        &self,
        session: SessionId,
        turn: u32,
        continuations: &mut u32,
        token: &CancellationToken,
    ) -> Result<Option<NextStep>, RunError> {
        const MAX_TODO_CONTINUATIONS: u32 = 3;
        if token.is_cancelled()
            || turn >= self.config.max_turns
            || *continuations >= MAX_TODO_CONTINUATIONS
        {
            return Ok(None);
        }
        let snapshot = self.store.current_view(session).await?;
        if let Some(reminder) = incomplete_tasks::check_incomplete_tasks(&snapshot.events) {
            *continuations += 1;
            tracing::info!(
                turn,
                continuations = *continuations,
                "intercepted premature final output with incomplete tasks"
            );
            self.append_meta_user(session, reminder).await?;
            return Ok(Some(NextStep::RunAgain));
        }
        Ok(None)
    }

    async fn complete_final_output(
        &self,
        session: SessionId,
        turn: u32,
        usage: Usage,
        text: String,
        token: &CancellationToken,
    ) -> Result<RunResult, RunError> {
        if let Some(ended) = self
            .verify_at_answer(session, turn, usage.clone(), token)
            .await?
        {
            return Ok(ended);
        }
        self.fire_background_memory(session).await;
        if token.is_cancelled() {
            return self.interrupted_at_boundary(session, turn, usage).await;
        }
        Ok(RunResult {
            outcome: RunOutcome::FinalOutput(text),
            turns: turn,
            usage,
        })
    }
}

#[cfg(test)]
mod tests;
