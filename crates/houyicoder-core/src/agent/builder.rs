//! Configures Runner collaborators and runtime policy.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use houyicoder_context::SessionDescriptorStore;
use houyicoder_context::SessionId;
use houyicoder_protocol::telemetry::TraceParent;
use houyicoder_resilience::resource_breaker::ResourceBreaker;

use crate::agent::SkillHookRegistrar;
use crate::agent::ToolRegistry;
use crate::agent::append::PromptRecorder;
use crate::agent::backbone::WorkspaceProbe;
use crate::agent::conditional_activation::ConditionalSkillActivator;
use crate::agent::context::prompt::date::now_millis;
use crate::agent::context::{AssemblyInput, ContextMeasurement};
use crate::agent::hook::CompactTrigger;
use crate::agent::hook::registry::HookRegistry;
use crate::agent::manifest::Summarizer;
use crate::agent::memory::{MemoryRuntime, MutationLog};
use crate::agent::multi_agent::bus_types::BusMessage;
use crate::agent::reducer::ToolOutputReducer;
use crate::agent::skill_reload::SkillReloadGuard;
use crate::agent::tools::{
    MemoryArchiveTool, MemoryDeleteTool, MemoryDemoteTool, MemoryPromoteTool, MemoryReadTool,
    MemorySearchTool, MemoryWriteTool,
};
use crate::agent::{RunError, Runner, VerifyGate};
use houyicoder_api::agent_event::AgentEventHandlers;
use houyicoder_api::cache_policy::CachePolicyProvider;
use houyicoder_api::cost_model::CostModelProvider;
use houyicoder_api::memory::MemoryProvider;
use houyicoder_api::result_catalog::ResultCatalog;
use houyicoder_api::skill::{SkillRegistry, SkillSnapshot};
use houyicoder_api::trust::TrustState;
use houyicoder_context::Disposition;
use houyicoder_context::MemoryOrigin;
use houyicoder_protocol::llm::ProviderError;
use houyicoder_protocol::llm::ToolDef;
use std::sync::RwLock;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

/// The capability-derived inputs one assembly reads: the tool schemas the
/// request declares, the frozen memory index, the skills the listing
/// announces, and every skill discovery found. Owned so the caller can hold
/// them across the assembler's borrow.
pub(crate) struct AssemblyParts {
    pub tool_defs: Vec<ToolDef>,
    pub active_rules: Option<String>,
    pub memory_index: Option<String>,
    pub announced_skills: Vec<SkillSnapshot>,
    pub discovered_skills: Vec<SkillSnapshot>,
    pub mcp_instructions: Option<String>,
}

impl AssemblyParts {
    /// The borrow the assembler reads.
    pub(crate) fn input(&self) -> AssemblyInput<'_> {
        AssemblyInput {
            tool_defs: &self.tool_defs,
            active_rules: self.active_rules.as_deref(),
            memory_index: self.memory_index.as_deref(),
            announced_skills: &self.announced_skills,
            discovered_skills: &self.discovered_skills,
            mcp_instructions: self.mcp_instructions.as_deref(),
        }
    }
}

impl Runner {
    /// Attach the aggregate resource breaker the sandbox enforces against, so
    /// status_snapshot reads the same breaker state. Consumes and returns self
    /// for chaining at the composition root (build_runner). The Arc is shared
    /// with the sandbox — both hold clones of the same breaker.
    pub fn with_breaker(mut self, breaker: Arc<ResourceBreaker>) -> Self {
        self.breaker = Some(breaker);
        self
    }

    /// Set the workspace used to discover project instructions.
    pub fn with_cwd(mut self, cwd: PathBuf) -> Self {
        self.context_builder = self.context_builder.with_cwd(cwd);
        self
    }

    /// Switch the cwd at runtime through a shared Arc<Runner> (worktree
    /// enter/exit). Writes the interior-mutable cwd + clears the cached
    /// measurement so the next build recomputes the system prompt with
    /// the new project context.
    pub fn switch_cwd(&self, cwd: PathBuf) {
        self.context_builder.switch_cwd(cwd);
    }

    /// A shared handle to the interior-mutable cwd, for a WorktreeController
    /// that repoints the cwd without a typed Runner handle (writes the Arc
    /// directly through composition).
    pub fn cwd_handle(&self) -> Arc<RwLock<PathBuf>> {
        self.context_builder.cwd_handle()
    }

    /// Install an optional post-run verification gate. After a run
    /// reaches FinalOutput the runner calls gate.verify before
    /// returning; a failed verify surfaces RunOutcome::VerifyFailed so the
    /// caller can re-prompt the model to fix its own work. None
    /// (the default) means no gate — FinalOutput passes through
    /// unchanged. Consumes and returns self for chaining at the
    /// composition root.
    pub fn with_verify_gate(mut self, gate: Arc<dyn VerifyGate>) -> Self {
        self.verify_gate = Some(gate);
        self
    }

    /// Set a ceiling on the run's cumulative token spend. The drive loop
    /// checks it before each model call and stops with BudgetExceeded once
    /// cumulative usage reaches the limit. None leaves the run unbounded.
    pub fn with_run_budget(mut self, limit: u64) -> Self {
        self.run_budget = Some(limit);
        self
    }

    /// Bind the trace the next turn runs under, or clear it with None. A host
    /// that starts a turn from a traced request sets it before driving the run
    /// and clears it after, so only traced work derives a child span.
    pub fn set_turn_trace(&self, trace: Option<TraceParent>) {
        if let Ok(mut slot) = self.turn_trace.lock() {
            *slot = trace;
        }
    }

    /// The trace the running turn is bound to, if the host set one.
    pub fn turn_trace(&self) -> Option<TraceParent> {
        self.turn_trace.lock().ok().and_then(|slot| *slot)
    }

    /// Note a span the running leg spent waiting for a person's approval.
    /// The leg's elapsed time carries it, so the turn's reported work
    /// subtracts it when the leg ends.
    pub fn deduct_approval_wait(&self, wait: Duration) {
        if let Ok(mut turn) = self.user_turn.lock() {
            turn.deduct_wait(wait);
        }
    }

    /// The approval wait noted for the running leg but not yet taken off a
    /// reported duration.
    pub fn approval_wait(&self) -> Duration {
        self.user_turn
            .lock()
            .map(|turn| turn.pending_wait())
            .unwrap_or_default()
    }

    /// Install all event-domain handlers before the runner is shared.
    pub fn set_event_handlers(&mut self, events: AgentEventHandlers) {
        self.memory.set_event_handlers(&events);
        self.events = events;
    }

    /// Install the bus inbox receiver for a spawned child. Call before the
    /// runner is shared. The drive loop drains this at each turn boundary, appending Inbox texts as user
    /// messages so a parent can steer a running child mid-task.
    pub fn set_inbox(&mut self, rx: UnboundedReceiver<BusMessage>) {
        *self.inbox.lock().expect("inbox lock") = Some(rx);
    }

    /// Clone the installed event handlers for a staged collaborator.
    pub fn event_handlers(&self) -> AgentEventHandlers {
        self.events.clone()
    }

    /// Install a fully constructed memory runtime. Registers the
    /// save_memory tool sharing the runtime's provider so main-agent saves
    /// and forked-extract saves land under the same lock, plus the two
    /// read-only tools the agent needs to find a memory again and read one
    /// body back before acting on it. Consumes and returns self for chaining
    /// at the composition root.
    pub fn install_memory(mut self, mut runtime: MemoryRuntime) -> Self {
        runtime.set_event_handlers(&self.events);
        if let Some(provider) = runtime.provider().cloned() {
            let recorder = runtime.install_primary_recorder();
            self.tools.register(Arc::new(
                MemoryWriteTool::new(provider.clone())
                    .with_origin(MemoryOrigin::PrimaryAgent)
                    .with_recorder(recorder.clone()),
            ));
            self.tools.register(Arc::new(
                MemorySearchTool::new(provider.clone()).with_reranker(runtime.reranker().cloned()),
            ));
            self.tools
                .register(Arc::new(MemoryReadTool::new(provider.clone())));
            self.tools.register(Arc::new(
                MemoryDeleteTool::new(provider.clone()).with_recorder(recorder.clone()),
            ));
            self.tools.register(Arc::new(
                MemoryArchiveTool::new(provider.clone()).with_recorder(recorder.clone()),
            ));
            self.tools.register(Arc::new(
                MemoryPromoteTool::new(provider.clone()).with_recorder(recorder.clone()),
            ));
            self.tools.register(Arc::new(
                MemoryDemoteTool::new(provider).with_recorder(recorder),
            ));
        }
        self.memory = runtime;
        self
    }

    /// Install memory writes and mutation tracking for an extraction run.
    pub(crate) fn install_extraction_memory(
        mut self,
        provider: Arc<dyn MemoryProvider>,
        recorder: Arc<MutationLog>,
        evidence: Arc<[houyicoder_context::SessionLogEntry]>,
        source_session: houyicoder_context::SessionId,
    ) -> Self {
        self.tools.register(Arc::new(
            MemoryWriteTool::new_extraction(provider.clone(), recorder, evidence)
                .with_source_session(source_session.to_string()),
        ));
        self.memory.install_provider(provider);
        self
    }

    /// Read access to the tool registry.
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// Install the hook registry. When set, the runner fires PreToolUse before
    /// each tool execution and PostToolUse / PostToolUseFailure after, then
    /// combines the verdicts to drive flow control (Deny blocks the call,
    /// Feedback surfaces a self-correction signal to the model, Observe is
    /// logged, Trigger fires a downstream event, Allow proceeds). None (the
    /// default) means no hooks fire at runtime. Consumes and returns self
    /// for chaining at the composition root, where settings-loaded hooks
    /// register before the runner is shared.
    pub fn with_hooks(mut self, hooks: Arc<HookRegistry>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// Install the skill-hook registrar shared by skill activation paths.
    /// dispatch. The registrar holds a live workspace-trust ref the server
    /// writes after the startup trust prompt resolves; both invocation paths
    /// call its register method after a skill body prepares. Unwired in tests
    /// and the pure-stub path: no skill hooks register and set_trust is a
    /// no-op.
    pub fn with_registrar(mut self, registrar: Arc<SkillHookRegistrar>) -> Self {
        self.registrar = Some(registrar);
        self
    }

    /// Install the path-gated skill activator used by file tools
    /// and the listing. None when off; the listing then shows every skill.
    pub fn with_conditional(mut self, conditional: Arc<dyn ConditionalSkillActivator>) -> Self {
        self.conditional = Some(conditional);
        self
    }

    /// Hold a hot-reload driver lifetime guard. The guard is never read;
    /// dropping it (with the runner) stops the watcher + thread. None means
    /// no hot-reload driver runs for this session.
    /// Set the hot-reload driver lifetime guard after construction (the
    /// builder chain ends before the reloader can be built, so the
    /// composition root sets it here). None when no driver was constructed.
    pub fn set_skill_reloader(&mut self, reloader: Option<Arc<dyn SkillReloadGuard>>) {
        self.skill_reloader = reloader;
    }

    /// Write the resolved workspace trust through the registrar. The server
    /// calls this once after the startup trust prompt so a Project or Local
    /// skill hook invoked later reads the resolved value, not the
    /// fail-closed default. No-op without a registrar.
    pub fn set_trust(&self, state: TrustState) {
        if let Some(r) = self.registrar.as_ref() {
            r.set_trust(state);
        }
    }

    /// Override the cache policy (defaults to the Auto three-breakpoint set).
    /// A provider with no prompt-cache support swaps NoCachePolicy; a
    /// config-driven explicit policy lands when that wires.
    pub fn with_cache_policy(mut self, policy: Arc<dyn CachePolicyProvider>) -> Self {
        self.cache_policy = policy;
        self
    }

    /// Override the per-provider cost model (defaults to the Anthropic-pricing
    /// rates). A multi-provider runtime swaps per active provider so the
    /// economy-driven compaction gate uses the right cache-read/write ratios.
    pub fn with_cost_model(mut self, model: Arc<dyn CostModelProvider>) -> Self {
        self.cost_model = model;
        self
    }

    /// A shared handle to the recall meter, so the composition root can pass
    /// the same Arc to the conversation recall tool (the tool bumps it on a
    /// match in the folded span) and the compaction path (it snapshots +
    /// resets to compute the recall rate). The composition root registers the
    /// tool with this handle so the tool + the runner share one counter.
    pub fn recall_meter(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.recall_meter)
    }

    /// Install a workspace probe for the re-derivable compaction backbone's
    /// derivation watermark. The composition root passes a GitWorkspaceProbe
    /// sharing the cwd handle so worktree switches propagate. Called pre-Arc,
    /// before sharing the runner. None (the default) means the backbone runs the
    /// log-rederivable layer only; the workspace watermark fields are None.
    pub fn set_workspace_probe(&mut self, probe: Arc<dyn WorkspaceProbe>) {
        self.workspace_probe = Some(probe);
    }

    /// Install a tool-output reducer. The isolate stage reduces a large tool
    /// result (strip ansi, head/tail, truncate) before serving it so the
    /// served preview is compact; the raw stays in the CAS. None (the
    /// default) ⇒ no reduction (the raw preview is served). The composition
    /// root wires a HotPathReducer for the built-in tools.
    pub fn with_reducer(mut self, reducer: Arc<dyn ToolOutputReducer>) -> Self {
        self.reducer = Some(reducer);
        self
    }

    /// Override the default recall meter with one the composition root
    /// constructed + shared with the conversation recall tool at
    /// registration time. The tool + the compaction path must share one
    /// Arc so the tool's bumps land on the counter the compaction path
    /// snapshots. The composition root constructs the meter, passes clones
    /// to the tool (at registration) + here (before the runner is shared),
    /// so both see the same counter.
    pub fn with_recall_meter(mut self, meter: Arc<AtomicU32>) -> Self {
        self.recall_meter = meter;
        self
    }

    /// Install the index the search tool answers from, so the host reports
    /// the same index the tool serves rather than a second fold of the log.
    pub fn with_result_catalog(mut self, catalog: Arc<dyn ResultCatalog>) -> Self {
        self.result_catalog = Some(catalog);
        self
    }

    /// The index the host and the search tool share, when one is installed.
    pub fn result_catalog(&self) -> Option<Arc<dyn ResultCatalog>> {
        self.result_catalog.as_ref().map(Arc::clone)
    }

    /// Install the skill registry used to build the
    /// skill-discovery listing attachment. The registry is discovered at
    /// startup; the same Arc is shared with the Skill tool (registered
    /// separately at the composition root) so invocation + listing see one
    /// set. None in tests and the pure-stub path (no listing attached).
    pub fn with_skill_registry(mut self, registry: Arc<dyn SkillRegistry>) -> Self {
        self.skill_registry = Some(registry);
        self
    }

    /// Queue startup warnings (bad settings fields, network policy typos)
    /// for the host to drain + surface as initial transcript system lines.
    /// A bad settings value must not silently become a no-op; these land
    /// synchronously at pair time (no async-sink race).
    pub fn with_startup_warnings(self, warnings: Vec<String>) -> Self {
        if let Ok(mut g) = self.startup_warnings.lock() {
            g.extend(warnings);
        }
        self
    }

    /// Delegate the served-models refresh to the provider. The host spawns
    /// this on the runtime at startup, fire-and-forget. The default provider
    /// impl is a no-op; the OpenAI-compatible impl fetches /v1/models and
    /// writes the cache.
    pub fn refresh_served_models(&self) -> houyicoder_async::PFut<'_, Result<(), ProviderError>> {
        self.provider.refresh_served_models()
    }

    /// Await running background memory tasks — recall selections first,
    /// then dream passes (reward-dream or consolidation) — until they
    /// finish or the timeout expires. Tests use this instead of polling
    /// dream_count on a sleep loop — the JoinHandle await is event-driven
    /// (the scheduler wakes on task completion), and the deadline is a
    /// safety bound, not a poll interval.
    pub async fn join_dreams(&self, timeout: Duration) {
        self.memory.join_background(timeout).await;
    }

    /// Auto compaction (fired by the pre-flight and overflow handlers): fold
    /// older events into a summary, persist a checkpoint manifest, append
    /// CompactionBoundary + Summary events, and fire hooks. Delegates to
    /// run_compaction so manual and auto share one pipeline. Returns true
    /// when progress was made (at least one Summarized event); false means
    /// the manifest is all-Verbatim and the caller must fail-closed.
    pub async fn compress(&self, session: SessionId) -> Result<bool, RunError> {
        // Compaction rewrites the prefix, so the next provider response will
        // likely show a cache-read drop. Cleared in append_turn_usage.
        self.cache_compact_flag.store(true, Ordering::Relaxed);
        let outcome = self.run_compaction(session, CompactTrigger::Auto).await?;
        Ok(outcome.made_progress)
    }

    /// System lifecycle seam for clear: hand the session to the memory
    /// runtime's before-clear boundary, which drops the cached index and
    /// submits the durable log to the background extraction pipeline.
    /// Infallible by contract — preservation never blocks the clear path;
    /// a failed extraction job retries off the durable log later.
    pub async fn before_clear(&self, session: SessionId) {
        self.memory.before_clear(session).await;
        // A clear is the boundary the user chose to rebuild the prompt, so the
        // project memory and date line are re-read here rather than on every
        // turn. The date line moves to the clear instant, which is the start
        // of the new session epoch.
        self.context_builder.set_epoch_start_ms(now_millis());
        self.context_builder.reset_frozen_prompt();
        self.reset_cache_break_baseline();
    }

    /// Override the default heuristic summarizer with an LLM-backed one. The
    /// composition root installs the production implementation and hands the
    /// same instance to every child, so all runners compress alike.
    pub fn with_summarizer(mut self, summarizer: Arc<dyn Summarizer>) -> Self {
        self.summarizer = summarizer;
        self
    }

    /// Record each durable user input as the session's latest task statement
    /// on its descriptor, so a reader learns what the session is about
    /// without opening its log. The composition root passes the same store
    /// the descriptor was materialized through.
    pub fn with_descriptor_store(mut self, store: Arc<dyn SessionDescriptorStore>) -> Self {
        self.prompt_recorder = Some(PromptRecorder::new(store));
        self
    }

    /// Override snapshot retention (TTL seconds + size cap bytes). The
    /// composition root calls this to tune pruning; defaults are seven days and
    /// one gibibyte.
    pub fn with_snapshot_retention(mut self, ttl_secs: u64, size_cap_bytes: u64) -> Self {
        self.snapshot_ttl_secs = ttl_secs;
        self.snapshot_size_cap_bytes = size_cap_bytes;
        self
    }

    /// Return the session-frozen memory index for the system prompt prefix.
    pub fn format_memory_index(&self) -> Option<String> {
        self.memory.format_index()
    }

    /// The capability-derived inputs one assembly reads. Built in one place so
    /// the turn path and the /context measurement hand the assembler the same
    /// tools, index, and skills. A second construction would let the reported
    /// footprint drift from the one the request pays.
    ///
    /// One discovery read feeds both skill lists: the announced skills the
    /// listing carries, and the whole discovered set the /context rows cover.
    /// The announced set is the listing's own, read from the same call the
    /// turn-entry listing makes, so a skill the listing does not announce
    /// never enters the counted set; the rows still cover discovery, so such
    /// a skill reaches the drill-down marked as the user's to invoke.
    pub(crate) fn assembly_parts(&self) -> AssemblyParts {
        let discovered_skills = self.skills_snapshot();
        let announced = self.announced_descriptors();
        let announced_names: HashSet<&str> = announced.iter().map(|d| d.name.as_str()).collect();
        let announced_skills = discovered_skills
            .iter()
            .filter(|snapshot| announced_names.contains(snapshot.descriptor.name.as_str()))
            .cloned()
            .collect();
        AssemblyParts {
            tool_defs: self.tools.tool_defs(),
            active_rules: self.memory.format_active_rules(),
            memory_index: self.format_memory_index(),
            announced_skills,
            discovered_skills,
            mcp_instructions: self.tools.instructions(),
        }
    }

    /// Token count of the compact summary text (the replacement for folded
    /// turns). Returns 0 when no compaction has run, when the summary is empty,
    /// and when the latest compaction predates a clear: the context the clear
    /// started carries no folded turn. Used to populate a "Compact buffer"
    /// category in /context.
    pub async fn compact_summary_tokens(&self, session: SessionId) -> u32 {
        let Ok(view) = self.store.current_view(session).await else {
            return 0;
        };
        let Some(manifest) = &view.manifest else {
            return 0;
        };
        let Some(summary) = &manifest.summary else {
            return 0;
        };
        self.context_builder.tokenizer().count(summary)
    }

    /// Format a compact summary for the /context view. Returns None when no
    /// compaction describes the context the session holds, which includes the
    /// case where the latest one predates a clear. Counts folded turn groups +
    /// truncates the summary preview to one line.
    pub async fn compact_summary(&self, session: SessionId) -> Option<String> {
        let view = self.store.current_view(session).await.ok()?;
        let compact_count = view.rewind_points.len();
        if compact_count == 0 {
            return None;
        }
        let manifest = view.manifest.as_ref()?;
        let folded: usize = manifest
            .plan
            .iter()
            .filter(|g| matches!(g.disposition, Disposition::Summarized))
            .count();
        let summary_preview = truncate_summary_preview(manifest.summary.as_deref());
        if summary_preview.is_empty() {
            Some(format!("{folded} earlier turns ({compact_count}x)"))
        } else {
            Some(format!(
                "{folded} earlier turns ({compact_count}x) · {summary_preview}"
            ))
        }
    }

    /// Measure the session and extract its compaction summary and summary token
    /// count from a single store view read so /context does not clone the event
    /// log three times.
    pub async fn session_context_snapshot(
        &self,
        session: SessionId,
    ) -> Result<(ContextMeasurement, Option<String>, u32), RunError> {
        let view = self.store.current_view(session).await?;
        let parts = self.assembly_parts();
        let assembled = self.context_builder.measure(
            &view.events,
            view.manifest.as_ref(),
            Some(self.store.backend()),
            &parts.input(),
        );
        let summary_tokens = view
            .manifest
            .as_ref()
            .and_then(|m| m.summary.as_deref())
            .map_or(0, |s| self.context_builder.tokenizer().count(s));
        let compact_summary = if view.rewind_points.is_empty() {
            None
        } else {
            view.manifest.as_ref().map(|manifest| {
                let compact_count = view.rewind_points.len();
                let folded: usize = manifest
                    .plan
                    .iter()
                    .filter(|g| matches!(g.disposition, Disposition::Summarized))
                    .count();
                let summary_preview = truncate_summary_preview(manifest.summary.as_deref());
                if summary_preview.is_empty() {
                    format!("{folded} earlier turns ({compact_count}x)")
                } else {
                    format!("{folded} earlier turns ({compact_count}x) · {summary_preview}")
                }
            })
        };
        Ok((assembled.measurement, compact_summary, summary_tokens))
    }
}

/// Truncate a compact summary to a one-line preview for /context. Takes the
/// first line + caps it at 80 chars, appending an ellipsis when truncated.
/// Char-safe (char_indices) so a multi-byte boundary never panics -- the
/// prior byte slice at 80 would panic on a CJK/emoji summary whose 80th
/// byte landed mid-char. None in -> empty preview (no summary yet).
fn truncate_summary_preview(summary: Option<&str>) -> String {
    let Some(s) = summary else {
        return String::new();
    };
    let line = s.lines().next().unwrap_or("").trim();
    if line.is_empty() || line.starts_with("Earlier conversation context (") {
        return String::new();
    }
    // char_indices().nth(80) is the byte offset of the 81st char; if present,
    // the line has >80 chars and we slice at that char boundary (safe).
    match line.char_indices().nth(80) {
        Some((boundary, _)) => format!("\"{}…\"", &line[..boundary]),
        None => format!("\"{line}\""),
    }
}

#[cfg(test)]
mod tests;
