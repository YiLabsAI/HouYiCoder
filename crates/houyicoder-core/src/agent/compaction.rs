//! Manual and automatic session compaction.
//!
//! Both paths share hooks, preservation, manifest persistence, and
//! provider-facing measurements. Hooks cannot block compaction. Automatic
//! retries use reason-scoped suppression; manual requests bypass it.

pub(crate) mod backbone;
pub(crate) mod economy;
pub(crate) mod manifest;

mod recording;

pub(crate) use recording::pre_flight_threshold;
mod shared_prefix;
mod summarization;

pub use recording::RecordedCompaction;
use recording::record_compaction;
pub use summarization::LlmSummarizer;

use std::collections::HashSet;
use std::future::pending;
use std::pin::pin;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tokio::select;
use tokio::time::interval;
use tokio_util::sync::CancellationToken;

use crate::agent::backbone::{derive_backbone, merge_summary};
use crate::agent::hook::{
    CompactTrigger, HookContext, HookEvent, HookPayload, HookVerdict, combine_verdicts,
};
use crate::agent::manifest::{
    CompressPolicy, ManifestBuild, SummarizerSpend, build_manifest_with_shared_summary, plan_fold,
};
use crate::agent::selection;
use crate::agent::{RunError, Runner};
use houyicoder_api::agent_event::{AgentEventHandlers, CompactingEvent, LivenessPhase};
use houyicoder_context::{
    CheckpointId, CheckpointManifest, CompactionOrigin, ContextError, Disposition, EventId,
    SessionEvent, SessionId, SessionLogEntry,
};
use houyicoder_protocol::frontend::status::OccupancySource;

/// Consecutive transient failures become sticky to prevent retry churn.
const MAX_CONSECUTIVE_TRANSIENT_FAILURES: u32 = 3;

/// Lock-free suppression state for automatic compaction retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum CompactionSuppression {
    /// Not suppressed — the steady state. Auto-compact may fire.
    None = 0,
    /// Resolvable failure: suppressed for the current turn, cleared at the
    /// next turn start so compaction self-repairs once the cause clears.
    Turn = 1,
    /// Fatal failure retrying cannot fix: survives turn boundaries, cleared
    /// only when the context budget changes (a model switch to a larger
    /// window).
    Sticky = 2,
}

impl CompactionSuppression {
    pub(crate) fn as_u8(self) -> u8 {
        self as u8
    }
    /// Decode the raw value. Unknown levels map to None so stale state cannot
    /// disable automatic compaction.
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Turn,
            2 => Self::Sticky,
            _ => Self::None,
        }
    }
    /// True when the level self-repairs at the next turn start (only Turn).
    pub(crate) fn clears_at_turn_start(self) -> bool {
        matches!(self, Self::Turn)
    }
}

/// Failure category controlling automatic retry scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuppressionCause {
    /// A failure that may resolve before the next turn.
    Transient,
    /// Corruption that retrying cannot repair.
    CorruptLog,
    /// A compaction that cannot reduce the overflowing context.
    NoProgress,
}

impl SuppressionCause {
    pub(crate) fn suppression_state(self) -> CompactionSuppression {
        match self {
            Self::Transient => CompactionSuppression::Turn,
            Self::CorruptLog | Self::NoProgress => CompactionSuppression::Sticky,
        }
    }
}

impl Runner {
    /// The current auto-compact suppression level. None in the steady state.
    pub(crate) fn compaction_suppression(&self) -> CompactionSuppression {
        CompactionSuppression::from_u8(self.compaction_suppression.load(Ordering::Relaxed))
    }
    /// Set the suppress level (the auto gates read it; manual /compact
    /// bypasses). A successful compact clears it to None.
    pub(crate) fn set_compaction_suppression(&self, level: CompactionSuppression) {
        self.compaction_suppression
            .store(level.as_u8(), Ordering::Relaxed);
    }
    /// Clear a sticky suppress when the context budget changes
    /// (a model switch to a larger window). Turn-level is left to the
    /// turn-start self-repair.
    pub(crate) fn clear_sticky_compaction_suppression(&self) {
        let prev = self.compaction_suppression();
        if !matches!(
            prev,
            CompactionSuppression::None | CompactionSuppression::Turn
        ) {
            self.set_compaction_suppression(CompactionSuppression::None);
        }
        // A context-budget change is a fresh start: a prior transient streak
        // no longer applies under the new window.
        self.compaction_transient_failures
            .store(0, Ordering::Relaxed);
    }
    /// Apply retry suppression for an automatic compaction failure.
    /// Transient failures become sticky after repeated retries; terminal
    /// causes become sticky immediately. Manual compaction bypasses this.
    pub(crate) fn record_compaction_failure(&self, reason: SuppressionCause) {
        let level = match reason {
            SuppressionCause::CorruptLog | SuppressionCause::NoProgress => {
                CompactionSuppression::Sticky
            }
            SuppressionCause::Transient => {
                let prev = self
                    .compaction_transient_failures
                    .fetch_add(1, Ordering::Relaxed);
                if prev + 1 >= MAX_CONSECUTIVE_TRANSIENT_FAILURES {
                    CompactionSuppression::Sticky
                } else {
                    CompactionSuppression::Turn
                }
            }
        };
        self.set_compaction_suppression(level);
    }
    /// Turn-start self-repair: a Turn-level suppress (a transient failure last
    /// turn) clears so auto-compact retries this turn. Sticky survives
    /// (it clears only on a context-budget change).
    pub(crate) fn repair_turn_start_suppression(&self) {
        if self.compaction_suppression().clears_at_turn_start() {
            self.set_compaction_suppression(CompactionSuppression::None);
        }
    }
}

/// Compaction result and the context token counts before and after it: the
/// last provider measurement when one exists, else the full assembled request
/// measured by the tokenizer.
pub struct CompactionOutcome {
    pub made_progress: bool,
    pub folded_count: usize,
    pub manifest_id: CheckpointId,
    pub pre_compact_tokens: u64,
    pub post_compact_tokens: u64,
    /// Folded-span recalls divided by events folded in this compaction.
    pub recall_rate: Option<f64>,
    /// Summary-only file paths divided by the backbone's touched-file set.
    pub conflict_rate: Option<f64>,
}

/// Reports one automatic compaction span to the frontend.
///
/// The start is emitted in begin and the end from the drop, so every exit
/// path (the normal return, an error a question mark propagates, or a cancel)
/// clears the frontend's compacting state exactly once. A drop also runs while
/// unwinding a panic.
struct CompactingGuard {
    events: AgentEventHandlers,
}

impl CompactingGuard {
    /// Emit the start and return the guard whose drop emits the end.
    fn begin(events: AgentEventHandlers, pre_tokens: u64) -> Self {
        events.emit_compacting(CompactingEvent {
            active: true,
            pre_tokens,
        });
        Self { events }
    }
}

impl Drop for CompactingGuard {
    fn drop(&mut self) {
        self.events.emit_compacting(CompactingEvent {
            active: false,
            pre_tokens: 0,
        });
    }
}

impl Runner {
    /// Announce a compaction span so the frontend shows progress and a child
    /// watchdog reads the phase as long-quiet rather than stalled.
    fn announce_compacting(&self, pre_tokens: u64) -> CompactingGuard {
        self.heartbeat(LivenessPhase::Compacting);
        CompactingGuard::begin(self.events.clone(), pre_tokens)
    }

    /// Record the compaction boundary, mapping a store failure into the run
    /// error and noting an automatic failure so a manual failure never
    /// suppresses later automatic recovery.
    #[expect(
        clippy::too_many_arguments,
        reason = "the boundary writer takes the fold facts as a flat set rather than a wrapper that exists for one call"
    )]
    async fn record_compaction_boundary(
        &self,
        session: SessionId,
        trigger: CompactTrigger,
        origin: CompactionOrigin,
        manifest: &CheckpointManifest,
        pre_compact_tokens: u64,
        post_compact_tokens: u64,
        duration_ms: u64,
    ) -> Result<recording::RecordedCompaction, RunError> {
        match record_compaction(
            &*self.store,
            session,
            manifest,
            origin,
            pre_compact_tokens,
            post_compact_tokens,
            duration_ms,
        )
        .await
        {
            Ok(recorded) => Ok(recorded),
            Err(e) => {
                if trigger == CompactTrigger::Auto {
                    let reason = match &e {
                        ContextError::Corrupt(_) => SuppressionCause::CorruptLog,
                        _ => SuppressionCause::Transient,
                    };
                    self.record_compaction_failure(reason);
                }
                Err(RunError::from(e))
            }
        }
    }

    /// The summarize pass calls an endpoint outside the turn loop. Its spend
    /// lands as a marked TurnUsage so the session account carries it while
    /// per-turn figures can leave it out.
    async fn record_compaction_spend(
        &self,
        session: SessionId,
        spend: Option<&SummarizerSpend>,
    ) -> Result<(), RunError> {
        if let Some(spend) = spend {
            self.append_compaction_usage(session, spend).await?;
            if let Ok(mut acc) = self.usage.lock() {
                acc.record_compaction(&spend.usage);
            }
        }
        Ok(())
    }

    /// Whether an idle compaction is worth running between turns. The runner
    /// holds one active session, so the argument names the session the server
    /// is scheduling and the decision reads the runner's latest provider
    /// measurement.
    pub fn idle_compaction_due(&self, _session: SessionId) -> bool {
        let Some(measured) = self.measured_occupancy_tokens() else {
            return false;
        };
        let tokens = u32::try_from(measured).unwrap_or(u32::MAX);
        let window = self.snapshot_inference().context_window;
        let overhead = self.static_overhead_tokens();
        let horizon = u32::try_from(economy::ECONOMY_HORIZON_CAP).unwrap_or(u32::MAX);
        self.compaction_due_between_turns(tokens, window, horizon, overhead)
    }

    /// Compact a session between turns while holding the driving slot. Returns
    /// an error with Busy when another driver holds the slot. A cancelled pass
    /// returns Ok with made_progress false before any boundary is recorded,
    /// leaving the pre-compaction log view intact for the next turn or a
    /// reset.
    pub async fn run_idle_compaction(
        &self,
        session: SessionId,
        cancel: CancellationToken,
    ) -> Result<CompactionOutcome, RunError> {
        let Some(_drive) = self.begin_drive() else {
            return Err(RunError::Busy);
        };
        let _cancel_slot = CancelSlotGuard::install(self, &cancel);
        self.run_compaction(
            session,
            CompactTrigger::Auto,
            CompactionOrigin::Idle,
            Some(&cancel),
        )
        .await
    }

    /// Compact a session through the shared manual and automatic pipeline.
    pub(crate) async fn run_compaction(
        &self,
        session: SessionId,
        trigger: CompactTrigger,
        origin: CompactionOrigin,
        cancel: Option<&CancellationToken>,
    ) -> Result<CompactionOutcome, RunError> {
        let current = self.store.current_view(session).await?;
        let previous_manifest = current.manifest;
        let events = current.events;
        // Prefer the last provider measurement, which is what the provider
        // actually billed and what the gauge showed. Without one, measure the
        // full request the tokenizer counts, system prompt, tools, memory, and
        // the selected transcript included.
        let pre_compact_tokens = self
            .measured_occupancy_tokens()
            .unwrap_or_else(|| self.full_context_tokens(&events, previous_manifest.as_ref()));
        let cancelled =
            || cancelled_compaction_outcome(previous_manifest.as_ref(), pre_compact_tokens);
        if is_cancelled(cancel) {
            return Ok(cancelled());
        }
        if trigger == CompactTrigger::Manual
            && let Some(prev) = previous_manifest.as_ref()
            && !has_compaction_work(&events, prev)
        {
            return Ok(no_progress_compaction_outcome(prev.id, pre_compact_tokens));
        }

        let compaction_started = Instant::now();
        let _compacting = self.announce_compacting(pre_compact_tokens);
        let Some(ManifestBuild {
            mut manifest,
            summary_spend,
        }) = self
            .build_compaction_manifest(
                session,
                &events,
                previous_manifest.as_ref(),
                trigger,
                pre_compact_tokens,
                cancel,
            )
            .await
        else {
            return Ok(cancelled());
        };
        if !self.before_compact_unless_cancelled(session, cancel).await {
            return Ok(cancelled());
        }
        let folded_count = folded_event_count(&manifest);
        let recall_rate = self.take_recall_rate(folded_count);
        let conflict_rate = self.merge_backbone_summary(&events, &mut manifest);

        let summary = manifest.summary.clone().unwrap_or_default();
        let manifest_id = manifest.id;
        // Measured before the boundary is written so the event can carry both
        // counts. The full request depends only on the events and the
        // manifest, not on the store writes.
        let post_compact_tokens = self.full_context_tokens(&events, Some(&manifest));
        let result = self
            .record_compaction_boundary(
                session,
                trigger,
                origin,
                &manifest,
                pre_compact_tokens,
                post_compact_tokens,
                elapsed_ms(compaction_started),
            )
            .await?;
        // A completed fold rewrites the prefix, so the next provider response
        // may report a cache-read drop. The turn usage path clears this flag.
        if result.made_progress {
            self.cache_compact_flag.store(true, Ordering::Relaxed);
        }
        self.record_compaction_spend(session, summary_spend.as_ref())
            .await?;
        self.set_compaction_suppression(CompactionSuppression::None);
        self.compaction_transient_failures
            .store(0, Ordering::Relaxed);
        // The pre-compact provider count cannot floor the rebuilt view.
        if let Ok(mut ol) = self.observability.lock() {
            ol.clear_last_turn_delta();
        }
        // Only a rewriting compaction replaces the provider-facing transcript.
        // A no-progress pass leaves the prefix and its held decisions intact.
        if result.made_progress {
            self.cached_prefix.invalidate();
        }

        // Reinject active memory recalls and skills so they survive the compaction boundary.
        if result.made_progress {
            self.memory.recall_after_compaction(session).await?;
            self.inject_skill_listing_and_body(session).await?;
        }
        // Re-measure the full context the next request will carry: system
        // prompt, tools, configured instructions, and the compacted tail. The
        // pre-compaction provider count is gone, so replace it with the
        // estimate and let the next provider report raise it again.
        self.reset_occupancy_after_compaction(session, &manifest)
            .await;

        let compression_ratio = if pre_compact_tokens > 0 {
            post_compact_tokens as f64 / pre_compact_tokens as f64
        } else {
            1.0
        };
        self.fire_post_compact(
            session,
            trigger,
            manifest_id,
            result.folded_count,
            compression_ratio,
            &summary,
        )
        .await;

        Ok(CompactionOutcome {
            made_progress: result.made_progress,
            folded_count,
            manifest_id,
            pre_compact_tokens,
            post_compact_tokens,
            recall_rate,
            conflict_rate,
        })
    }

    async fn before_compact_unless_cancelled(
        &self,
        session: SessionId,
        cancel: Option<&CancellationToken>,
    ) -> bool {
        select! {
            _ = self.memory.before_compact(session) => !is_cancelled(cancel),
            _ = wait_for_cancel(cancel) => false,
        }
    }

    /// Fire PreCompact hooks, try the shared-prefix summary, and build the
    /// manifest while keeping the compaction heartbeat alive.
    async fn build_compaction_manifest(
        &self,
        session: SessionId,
        events: &[SessionLogEntry],
        manifest: Option<&CheckpointManifest>,
        trigger: CompactTrigger,
        pre_compact_tokens: u64,
        cancel: Option<&CancellationToken>,
    ) -> Option<ManifestBuild> {
        // Hooks may steer summarization but cannot block overflow recovery.
        let custom_instructions = select! {
            instructions = self.fire_pre_compact(
                session,
                trigger,
                events.len(),
                pre_compact_tokens as usize,
            ) => instructions,
            _ = wait_for_cancel(cancel) => return None,
        };
        if is_cancelled(cancel) {
            return None;
        }
        let policy = CompressPolicy::default();
        let build = async {
            let fold = plan_fold(events, manifest, &policy);
            let shared = if fold.has_folded_events() {
                self.shared_summary(events, manifest, &policy, custom_instructions.as_deref())
                    .await
            } else {
                None
            };
            build_manifest_with_shared_summary(
                events,
                manifest,
                fold,
                self.summarizer.as_ref(),
                custom_instructions.as_deref(),
                shared,
            )
            .await
        };
        let mut build = pin!(build);
        let mut beat = interval(Duration::from_secs(60));
        beat.tick().await;
        loop {
            select! {
                out = &mut build => return Some(out),
                _ = beat.tick() => self.heartbeat(LivenessPhase::Compacting),
                _ = wait_for_cancel(cancel) => return None,
            }
        }
    }

    fn take_recall_rate(&self, folded_count: usize) -> Option<f64> {
        let recalls = self.recall_meter.swap(0, Ordering::Relaxed);
        (folded_count > 0 && recalls > 0).then(|| recalls as f64 / folded_count as f64)
    }

    /// Run the preferred shared-prefix summary call when older history folds.
    async fn shared_summary(
        &self,
        events: &[SessionLogEntry],
        manifest: Option<&CheckpointManifest>,
        policy: &CompressPolicy,
        custom_instructions: Option<&str>,
    ) -> Option<shared_prefix::SharedSummary> {
        let selected = match manifest {
            Some(manifest) => {
                selection::apply_manifest(events, manifest, Some(self.store.backend()))
            }
            None => events.to_vec(),
        };
        shared_prefix::summarize(self, &selected, custom_instructions, policy.tail_turns).await
    }

    /// Tokens of the full request the tokenizer counts: system prompt, tools,
    /// memory, skills, and the transcript selected through the manifest.
    fn full_context_tokens(
        &self,
        events: &[SessionLogEntry],
        manifest: Option<&CheckpointManifest>,
    ) -> u64 {
        let parts = self.assembly_parts();
        let assembled = self.context_builder.measure(
            events,
            manifest,
            Some(self.store.backend()),
            &parts.input(),
        );
        u64::from(assembled.measurement.token_count())
    }

    /// The last provider-reported occupancy, when the current figure came from
    /// a provider response rather than a local estimate.
    fn measured_occupancy_tokens(&self) -> Option<u64> {
        let usage = self.usage.lock().ok()?;
        let occupancy = usage.occupancy()?;
        (occupancy.source == OccupancySource::Measured).then_some(u64::from(occupancy.tokens))
    }
}

struct CancelSlotGuard<'a> {
    runner: &'a Runner,
}

impl<'a> CancelSlotGuard<'a> {
    fn install(runner: &'a Runner, token: &CancellationToken) -> Self {
        *runner.cancel.lock().expect("cancel mutex") = Some(token.clone());
        Self { runner }
    }
}

impl Drop for CancelSlotGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.runner.cancel.lock() {
            *slot = None;
        }
    }
}

fn is_cancelled(cancel: Option<&CancellationToken>) -> bool {
    cancel.is_some_and(CancellationToken::is_cancelled)
}

async fn wait_for_cancel(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => pending::<()>().await,
    }
}

fn no_progress_compaction_outcome(manifest_id: CheckpointId, tokens: u64) -> CompactionOutcome {
    CompactionOutcome {
        made_progress: false,
        folded_count: 0,
        manifest_id,
        pre_compact_tokens: tokens,
        post_compact_tokens: tokens,
        recall_rate: None,
        conflict_rate: None,
    }
}

fn cancelled_compaction_outcome(
    manifest: Option<&CheckpointManifest>,
    pre_compact_tokens: u64,
) -> CompactionOutcome {
    no_progress_compaction_outcome(
        manifest.map(|m| m.id).unwrap_or_default(),
        pre_compact_tokens,
    )
}

fn has_compaction_work(events: &[SessionLogEntry], prev: &CheckpointManifest) -> bool {
    if prev.summary.as_deref().is_some_and(|s| s.len() > 80_000) {
        return true;
    }
    let prev_ids: HashSet<EventId> = prev
        .plan
        .iter()
        .flat_map(|g| g.event_ids.iter().copied())
        .collect();
    events.iter().any(|e| {
        !prev_ids.contains(&e.id) && matches!(e.event, SessionEvent::AssistantMessage { .. })
    })
}

impl Runner {
    fn merge_backbone_summary(
        &self,
        events: &[SessionLogEntry],
        manifest: &mut CheckpointManifest,
    ) -> Option<f64> {
        let summary = manifest.summary.take()?;
        let folded_ids: HashSet<EventId> = manifest
            .plan
            .iter()
            .filter(|group| group.disposition == Disposition::Summarized)
            .flat_map(|group| group.event_ids.iter().copied())
            .collect();
        if folded_ids.is_empty() {
            manifest.summary = Some(summary);
            return None;
        }
        let backbone = derive_backbone(events, &folded_ids, self.workspace_probe.as_deref());
        let (merged, conflict) = merge_summary(&summary, &backbone);
        manifest.summary = Some(merged);
        Some(conflict.rate)
    }

    /// Fire PreCompact hooks and return the merged custom instructions (the
    /// return channel). Inject verdict outputs are joined into one string;
    /// all other verdicts are recorded as observations via append_hook_signals
    /// and do not block. None when no hook produced Inject content.
    async fn fire_pre_compact(
        &self,
        session: SessionId,
        trigger: CompactTrigger,
        event_count: usize,
        token_estimate: usize,
    ) -> Option<String> {
        let reg = self.hooks.as_ref()?;
        let ctx = HookContext {
            event: HookEvent::PreCompact,
            payload: HookPayload::PreCompact {
                trigger,
                pre_compact_event_count: event_count,
                pre_compact_token_estimate: token_estimate,
            },
            session,
        };
        let outcomes = self.run_hooks(reg, ctx).await;
        self.append_hook_signals(session, HookEvent::PreCompact, None, &outcomes)
            .await;
        let _verdict = combine_verdicts(outcomes.iter().map(|o| o.result.clone()));
        let injects: Vec<String> = outcomes
            .iter()
            .filter_map(|o| match &o.result {
                Ok(HookVerdict::Inject(content)) => Some(content.clone()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect();
        if injects.is_empty() {
            None
        } else {
            Some(injects.join("\n\n"))
        }
    }

    /// Fire PostCompact hooks after the summary records. Non-blocking: the
    /// verdict is recorded for audit but does not affect flow (compaction
    /// already happened). Carries the summary text + structured metrics.
    async fn fire_post_compact(
        &self,
        session: SessionId,
        trigger: CompactTrigger,
        checkpoint_id: CheckpointId,
        folded_turns: usize,
        compression_ratio: f64,
        compact_summary: &str,
    ) {
        let Some(reg) = self.hooks.as_ref() else {
            return;
        };
        let ctx = HookContext {
            event: HookEvent::PostCompact,
            payload: HookPayload::PostCompact {
                trigger,
                checkpoint_id,
                folded_turns,
                compression_ratio,
                compact_summary: compact_summary.to_string(),
            },
            session,
        };
        let outcomes = self.run_hooks(reg, ctx).await;
        self.append_hook_signals(session, HookEvent::PostCompact, None, &outcomes)
            .await;
        let _verdict = combine_verdicts(outcomes.into_iter().map(|o| o.result));
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn folded_event_count(manifest: &CheckpointManifest) -> usize {
    manifest
        .plan
        .iter()
        .filter(|group| group.disposition == Disposition::Summarized)
        .map(|group| group.event_ids.len())
        .sum()
}

#[cfg(test)]
mod tests;
