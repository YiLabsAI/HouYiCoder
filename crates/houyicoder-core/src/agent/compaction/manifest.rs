//! Builds immutable compaction plans from the append-only event log.
//!
//! Recent assistant turns remain Verbatim; older turns become Summarized.
//! Plans operate on complete API rounds so thinking and tool-use blocks cannot
//! receive different dispositions. Applying a plan changes the selected view,
//! never the underlying log.

use std::time::{SystemTime, UNIX_EPOCH};

use super::backbone::strip_backbone_block;
use super::shared_prefix::SharedSummary;
use crate::agent::context::Tokenizer;
use houyicoder_async::PFut;
use houyicoder_context::{
    CheckpointId, CheckpointManifest, Disposition, SessionEvent, SessionLogEntry,
};
use houyicoder_context::{EventId, TurnGroup};
use houyicoder_protocol::llm::Usage;
use std::any::Any;
use std::collections::HashSet;
use std::error::Error;
use std::fmt::Display;
use std::fmt::Formatter;
use std::mem::take;

/// Knobs for the compaction disposition policy.
#[derive(Debug, Clone)]
pub struct CompressPolicy {
    /// Number of recent assistant turns (API rounds) kept verbatim in the
    /// assembled context. The unit is the assistant response, not the user prompt.
    pub tail_turns: usize,
    /// Token-budget ceiling on the verbatim tail. 0 disables the ceiling so
    /// tail_turns alone governs the boundary.
    pub preserve_recent_tokens: usize,
    /// Reserved byte threshold for externalizing large tool results. It does
    /// not affect disposition planning; 0 disables externalization.
    pub large_output_bytes: usize,
}

impl Default for CompressPolicy {
    fn default() -> Self {
        Self {
            tail_turns: 4,
            preserve_recent_tokens: 0,
            large_output_bytes: 8192,
        }
    }
}

/// Error returned when summarization cannot produce text.
#[derive(Debug)]
pub enum SummarizeError {
    /// The LLM call failed (provider error, network, etc.).
    LlmFailed(String),
    /// No events to summarize (empty folded span).
    Empty,
}

impl Display for SummarizeError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LlmFailed(msg) => write!(f, "summarizer LLM call failed: {msg}"),
            Self::Empty => write!(f, "no events to summarize"),
        }
    }
}

impl Error for SummarizeError {}

/// The provider spend of one summarization pass, with the model that billed
/// it. The summarizer calls an endpoint outside the turn loop, so the cost
/// travels with the result and the caller records it against the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummarizerSpend {
    pub model: String,
    pub usage: Usage,
}

/// What a summarization pass produced: the text, and the provider spend when
/// the pass called an endpoint. Heuristic summarization is free, so its spend
/// is None.
#[derive(Debug, Clone)]
pub struct SummaryOutcome {
    pub text: String,
    pub spend: Option<SummarizerSpend>,
}

/// A built manifest together with the spend of the summarize pass that
/// produced its summary. The caller records that spend against the session,
/// because the pass runs outside the turn loop and no turn would carry it.
#[derive(Debug, Clone)]
pub struct ManifestBuild {
    pub manifest: CheckpointManifest,
    pub summary_spend: Option<SummarizerSpend>,
}

/// Produces summary text for events assigned a Summarized disposition.
pub trait Summarizer: Send + Sync + Any {
    /// Summarize the folded events. Provider-backed implementations may merge
    /// custom_instructions into their prompt; deterministic ones may ignore it.
    fn summarize<'a>(
        &'a self,
        events: &'a [SessionLogEntry],
        custom_instructions: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>>;

    /// Type introspection for wiring verification (the composition root
    /// asserts the production runner carries an LlmSummarizer, not the
    /// heuristic placeholder). Each concrete impl returns self; the method
    /// is required (no default) because the self-to-Any upcast needs a
    /// Sized Self, which holds inside each impl but not on the trait object.
    fn as_any(&self) -> &dyn Any;
}

/// Placeholder summarizer: returns a deterministic one-line note counting the
/// folded events. No LLM dependency — exists so build_manifest can populate the
/// manifest's summary field without a provider, and as the fallback when the
/// LLM summarizer fails or no provider is wired.
pub struct HeuristicSummarizer;

impl Summarizer for HeuristicSummarizer {
    fn summarize<'a>(
        &'a self,
        events: &'a [SessionLogEntry],
        _custom_instructions: Option<&'a str>,
    ) -> PFut<'a, Result<SummaryOutcome, SummarizeError>> {
        if events.is_empty() {
            return Box::pin(async move { Err(SummarizeError::Empty) });
        }
        let turns = events
            .iter()
            .filter(|e| matches!(e.event, SessionEvent::AssistantMessage { .. }))
            .count();
        let count = events.len();
        let prior = events.iter().find_map(|entry| match &entry.event {
            SessionEvent::Summary { text } => Some(text.clone()),
            _ => None,
        });
        Box::pin(async move {
            let note = format!("Earlier conversation context ({turns} turns, {count} events).");
            Ok(SummaryOutcome {
                text: match prior {
                    Some(text) => format!("{text}\n\n{note}"),
                    None => note,
                },
                spend: None,
            })
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// AssistantTextDelta is a streaming audit chunk subsumed by the authoritative
/// AssistantMessage at turn end. The assembly skips it; the manifest skips it
/// too (no disposition, not in the folded span).
fn is_delta(kind: &SessionEvent) -> bool {
    matches!(kind, SessionEvent::AssistantTextDelta { .. })
}

/// Build a CheckpointManifest over the given events per the policy. Calls the
/// summarizer to produce the summary text for the folded (Summarized) span.
/// (SystemTime::now stamps ts, so the manifest is not byte-reproducible across
/// runs — fine, the ts is a checkpoint label.)
///
/// Disposition rules:
/// 1. The last tail_turns assistant turns (API rounds — every event at or
///    after the boundary AssistantMessage) are Verbatim. The unit is the
///    assistant response, not the user prompt: a single user prompt can drive
///    dozens of assistant turns in an agentic coding session, and counting
///    user turns would leave the whole session verbatim (compaction never
///    fires). The boundary unit is the API-round grouping for the same
///    reason; this design keeps a verbatim tail rather than summarizing the
///    whole conversation.
/// 2. All events before the boundary are Summarized.
/// 3. preserve_recent_tokens (when above 0) caps the verbatim tail's token
///    estimate; the oldest verbatim turns fold into the summary until it fits.
///
/// The plan is per turn group, not per event. A new group starts at each
/// AssistantMessage (an API-round boundary) so thinking and its tool_use
/// blocks always share a group and a disposition. A tool_result that Isolate externalized to a
/// block_ref marker stays in its round's group — the marker is small and the
/// round stays integral. Referenced is not assigned here; the Isolate stage
/// (PostToolUse) does the externalization before Compress runs.
///
/// AssistantTextDelta events are streaming audit chunks subsumed by the
/// authoritative AssistantMessage at turn end; the assembly skips them, so the
/// manifest skips them too — they get no disposition and are not in the folded
/// span (otherwise the LLM summarizer would see duplicated text).
///
/// Pair invariant: thinking and its tool_use share a group, so the pair is
/// structurally integral — a debug_assert guards that every event lands in
/// exactly one group and every group is non-empty.
pub async fn build_manifest(
    events: &[SessionLogEntry],
    policy: &CompressPolicy,
    summarizer: &dyn Summarizer,
    custom_instructions: Option<&str>,
) -> ManifestBuild {
    build_manifest_from(events, None, policy, summarizer, custom_instructions).await
}

/// Build a CheckpointManifest over events, reusing a prior manifest's summary
/// for already-folded history so repeated compactions summarize only the
/// prior summary plus newly appended events instead of re-reading from start.
pub async fn build_manifest_from(
    events: &[SessionLogEntry],
    prev: Option<&CheckpointManifest>,
    policy: &CompressPolicy,
    summarizer: &dyn Summarizer,
    custom_instructions: Option<&str>,
) -> ManifestBuild {
    let fold = plan_fold(events, prev, policy);
    build_manifest_with_shared_summary(events, prev, fold, summarizer, custom_instructions, None)
        .await
}

/// The disposition plan and folded span for one manifest build, computed once
/// so the shared-prefix pass and the manifest builder read the same fold
/// decision instead of planning it twice.
pub(super) struct FoldPlan {
    plan: Vec<TurnGroup>,
    folded: Vec<SessionLogEntry>,
}

impl FoldPlan {
    /// Whether the policy folds at least one event, so a summary is needed.
    pub(super) fn has_folded_events(&self) -> bool {
        !self.folded.is_empty()
    }
}

/// Plan dispositions and turn groups for this log and policy.
pub(super) fn plan_fold(
    events: &[SessionLogEntry],
    prev: Option<&CheckpointManifest>,
    policy: &CompressPolicy,
) -> FoldPlan {
    let tokenizer = Tokenizer::new();
    let (dispositions, folded) = plan_dispositions(events, prev, policy, &tokenizer);
    FoldPlan {
        plan: group_into_turn_groups(events, &dispositions),
        folded,
    }
}

/// Build a manifest with a summary already produced by the shared-prefix
/// pass, or run the configured summarizer when that pass did not answer or
/// produced no usable text. Spend from both calls merges into the pass total.
pub(super) async fn build_manifest_with_shared_summary(
    events: &[SessionLogEntry],
    prev: Option<&CheckpointManifest>,
    fold: FoldPlan,
    summarizer: &dyn Summarizer,
    custom_instructions: Option<&str>,
    shared: Option<SharedSummary>,
) -> ManifestBuild {
    let session = events.first().map(|e| e.session).unwrap_or_default();
    let last_event = events.last().map(|e| e.id).unwrap_or_default();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let FoldPlan {
        plan,
        folded: folded_owned,
    } = fold;

    let mut summary_spend = shared.as_ref().and_then(|s| s.spend.clone());
    let shared_text = shared.and_then(|s| s.text);
    let has_summary_groups = plan
        .iter()
        .any(|group| group.disposition == Disposition::Summarized);
    let inherited = |prior: &CheckpointManifest| {
        prior.summary.as_deref().map(|text| {
            if has_summary_groups {
                strip_backbone_block(text).to_string()
            } else {
                text.to_string()
            }
        })
    };
    let summary = if folded_owned.is_empty() {
        prev.and_then(inherited)
    } else if let Some(text) = shared_text {
        Some(text)
    } else {
        match summarizer
            .summarize(&folded_owned, custom_instructions)
            .await
        {
            Ok(outcome) => {
                summary_spend = combine_spend(summary_spend, outcome.spend);
                Some(outcome.text)
            }
            Err(SummarizeError::Empty) => prev.and_then(inherited),
            Err(SummarizeError::LlmFailed(_)) => {
                // Preserve progress when provider summarization fails. A
                // failed pass reports no usage, so no spend is recorded.
                HeuristicSummarizer
                    .summarize(&folded_owned, custom_instructions)
                    .await
                    .ok()
                    .map(|outcome| outcome.text)
            }
        }
    };

    // 5. Structural guard: every non-delta event lands in exactly one group,
    //    and every group is non-empty. The grouping construction guarantees
    //    this; the assert catches a regression that would orphan an event
    //    (no disposition) or double-count one.
    debug_assert!(
        groups_cover_all(events, &plan),
        "manifest groups do not cover every non-delta event"
    );

    ManifestBuild {
        manifest: CheckpointManifest {
            id: CheckpointId::new(),
            session,
            last_event,
            summary,
            plan,
            ts,
        },
        summary_spend,
    }
}

/// Add the spend of a second summary call to the pass total. Both calls bill
/// the session, so their usage adds; a model switch between them keeps the
/// first model as the attribution label and logs the mismatch.
fn combine_spend(
    first: Option<SummarizerSpend>,
    second: Option<SummarizerSpend>,
) -> Option<SummarizerSpend> {
    match (first, second) {
        (None, next) => next,
        (Some(prior), None) => Some(prior),
        (Some(prior), Some(next)) => {
            if prior.model != next.model {
                tracing::warn!(
                    shared_model = %prior.model,
                    fallback_model = %next.model,
                    "compaction spend spans two models; attributing the pass to the first"
                );
            }
            Some(SummarizerSpend {
                model: prior.model,
                usage: prior.usage.saturating_add(&next.usage),
            })
        }
    }
}

fn plan_dispositions(
    events: &[SessionLogEntry],
    prev: Option<&CheckpointManifest>,
    policy: &CompressPolicy,
    tokenizer: &Tokenizer,
) -> (Vec<Disposition>, Vec<SessionLogEntry>) {
    match prev {
        Some(prior) => {
            let summarized_ids: HashSet<_> = prior
                .plan
                .iter()
                .filter(|group| group.disposition == Disposition::Summarized)
                .flat_map(|group| group.event_ids.iter().copied())
                .collect();
            let selected: Vec<_> = events
                .iter()
                .filter(|entry| {
                    !summarized_ids.contains(&entry.id)
                        && !is_delta(&entry.event)
                        && !matches!(entry.event, SessionEvent::Summary { .. })
                })
                .cloned()
                .collect();
            let mut boundary = verbatim_boundary(&selected, policy.tail_turns);
            if policy.preserve_recent_tokens > 0 {
                boundary = apply_token_ceiling(
                    &selected,
                    boundary,
                    policy.preserve_recent_tokens,
                    tokenizer,
                );
            }
            let verbatim_ids: HashSet<EventId> =
                selected[boundary..].iter().map(|e| e.id).collect();
            let dispositions = events
                .iter()
                .map(|e| {
                    if verbatim_ids.contains(&e.id) {
                        Disposition::Verbatim
                    } else {
                        Disposition::Summarized
                    }
                })
                .collect();
            let mut folded: Vec<_> = selected[..boundary]
                .iter()
                .filter(|e| {
                    !is_delta(&e.event) && !matches!(e.event, SessionEvent::SkillBody { .. })
                })
                .cloned()
                .collect();
            if let (Some(text), Some(first)) = (&prior.summary, folded.first()) {
                folded.insert(
                    0,
                    SessionLogEntry {
                        id: EventId::new(),
                        session: first.session,
                        ts: first.ts,
                        prev_hash: None,
                        event: SessionEvent::Summary {
                            text: strip_backbone_block(text).to_string(),
                        },
                    },
                );
            }
            (dispositions, folded)
        }
        None => {
            let mut boundary = verbatim_boundary(events, policy.tail_turns);
            if policy.preserve_recent_tokens > 0 {
                boundary =
                    apply_token_ceiling(events, boundary, policy.preserve_recent_tokens, tokenizer);
            }
            let dispositions: Vec<Disposition> = (0..events.len())
                .map(|i| {
                    if i >= boundary {
                        Disposition::Verbatim
                    } else {
                        Disposition::Summarized
                    }
                })
                .collect();
            let folded = events
                .iter()
                .zip(dispositions.iter())
                .filter(|(e, d)| {
                    !is_delta(&e.event)
                        && **d == Disposition::Summarized
                        && !matches!(e.event, SessionEvent::SkillBody { .. })
                })
                .map(|(e, _)| e.clone())
                .collect();
            (dispositions, folded)
        }
    }
}

/// Group events into TurnGroups. A new group starts at each AssistantMessage
/// (an API-round boundary) and
/// when the disposition changes, so thinking and its tool_use blocks always
/// stay in the same group. AssistantTextDelta events are skipped (no
/// disposition). The turn_id is the AssistantMessage id when the group
/// contains one, else the first event's id (a leading user prompt or a bare
/// tool_result).
fn group_into_turn_groups(
    events: &[SessionLogEntry],
    dispositions: &[Disposition],
) -> Vec<TurnGroup> {
    let mut groups: Vec<TurnGroup> = Vec::new();
    let mut current_ids: Vec<EventId> = Vec::new();
    let mut current_disp: Option<Disposition> = None;
    let mut current_turn_id: Option<EventId> = None;

    for (i, e) in events.iter().enumerate() {
        if is_delta(&e.event) {
            continue;
        }
        let disp = dispositions[i];
        let is_asst = matches!(e.event, SessionEvent::AssistantMessage { .. });
        // A new group starts at each AssistantMessage (a new API round) and
        // when the disposition changes. The assistant boundary keeps one
        // round's thinking + tool_use in one group; the disposition boundary
        // keeps Summarized and Verbatim spans apart.
        if let Some(disposition) = current_disp
            && (disposition != disp || (is_asst && !current_ids.is_empty()))
        {
            groups.push(TurnGroup {
                turn_id: current_turn_id.unwrap_or(current_ids[0]),
                disposition,
                event_ids: take(&mut current_ids),
            });
            current_turn_id = None;
        }
        current_ids.push(e.id);
        current_disp = Some(disp);
        if is_asst {
            current_turn_id = Some(e.id);
        }
    }
    if !current_ids.is_empty() {
        let Some(disposition) = current_disp else {
            return groups;
        };
        groups.push(TurnGroup {
            turn_id: current_turn_id.unwrap_or(current_ids[0]),
            disposition,
            event_ids: current_ids,
        });
    }
    groups
}

/// Verify every non-delta event lands in exactly one group, and every group
/// is non-empty. The structural pair invariant (thinking + tool_use share a
/// group) falls out of the grouping; this guard catches a regression that
/// would orphan an event (no disposition applied) or duplicate one.
fn groups_cover_all(events: &[SessionLogEntry], plan: &[TurnGroup]) -> bool {
    let mut seen: HashSet<houyicoder_context::EventId> = HashSet::new();
    for g in plan {
        if g.event_ids.is_empty() {
            return false;
        }
        for id in &g.event_ids {
            if !seen.insert(*id) {
                return false; // duplicated across groups
            }
        }
    }
    // Every non-delta event must appear in some group.
    events.iter().all(|e| {
        if is_delta(&e.event) {
            return true;
        }
        seen.contains(&e.id)
    })
}

/// Index of the first verbatim event: the AssistantMessage that starts the
/// tail_turns-th-from-last assistant turn (API round). events[boundary..] is
/// the verbatim tail. Returns events.len() when tail_turns is 0 (nothing
/// verbatim) and 0 when there are fewer than tail_turns assistant turns (keep
/// all verbatim). The unit is the assistant response, not the user prompt: a
/// single user prompt can drive dozens of assistant turns in an agentic
/// session, so counting user turns would leave the whole session verbatim.
fn verbatim_boundary(events: &[SessionLogEntry], tail_turns: usize) -> usize {
    if events.is_empty() || tail_turns == 0 {
        return if events.is_empty() { 0 } else { events.len() };
    }
    let mut count = 0usize;
    for i in (0..events.len()).rev() {
        if matches!(events[i].event, SessionEvent::AssistantMessage { .. }) {
            count += 1;
            if count == tail_turns {
                return i;
            }
        }
    }
    // Fewer assistant turns than tail_turns: nothing to fold, keep all.
    0
}

/// Index of the trailing unanswered user input: the last UserInput when no
/// assistant message follows it, else events.len(). The verbatim tail never
/// starts after this index, so the prompt the next call carries always stays
/// in the request instead of folding into the summary. The shared-prefix
/// summary reads the same boundary to leave that prompt out of its request.
pub(super) fn unanswered_user_boundary(events: &[SessionLogEntry]) -> usize {
    let Some(user) = events
        .iter()
        .rposition(|entry| matches!(entry.event, SessionEvent::UserInput { .. }))
    else {
        return events.len();
    };
    let answered = events[user + 1..]
        .iter()
        .any(|entry| matches!(entry.event, SessionEvent::AssistantMessage { .. }));
    if answered { events.len() } else { user }
}

/// Shrink the verbatim tail (advance the boundary forward past assistant
/// turns) until its token estimate fits the ceiling. The trailing unanswered
/// user input is never folded, and when the tail never fits the boundary
/// stops at that input so the summary covers the rest.
fn apply_token_ceiling(
    events: &[SessionLogEntry],
    boundary: usize,
    ceiling: usize,
    tokenizer: &Tokenizer,
) -> usize {
    let floor = unanswered_user_boundary(events);
    let mut boundary = boundary.min(floor);
    while boundary < events.len() {
        let tokens = estimate_tokens(&events[boundary..], tokenizer);
        if tokens <= ceiling || boundary >= floor {
            return boundary;
        }
        // Advance past the assistant turn that currently starts the verbatim tail.
        let next = (boundary + 1..floor)
            .find(|&i| matches!(events[i].event, SessionEvent::AssistantMessage { .. }));
        match next {
            Some(i) => boundary = i,
            None => return floor,
        }
    }
    boundary
}

fn estimate_tokens(events: &[SessionLogEntry], tokenizer: &Tokenizer) -> usize {
    events
        .iter()
        .map(|e| estimate_event_tokens(e, tokenizer))
        .sum()
}

/// Estimate one event's model-visible payload without assembly side effects.
///
/// Counts what the model sees after assembly: user/assistant text, tool
/// names and inputs, tool results, skill bodies, injected notifications.
/// Reasoning, summaries, and lifecycle markers are excluded because
/// the assembly skips them. Used by the verbatim-tail budget, so the tail
/// boundary is placed against the same model-visible token count the
/// estimator reports.
fn estimate_event_tokens(event: &SessionLogEntry, tokenizer: &Tokenizer) -> usize {
    let count = |s: &str| tokenizer.count(s) as usize;
    match &event.event {
        SessionEvent::UserInput { text }
        | SessionEvent::MetaUser { text }
        | SessionEvent::MidTurnInput { text, .. }
        | SessionEvent::MemoryRecall { text, .. }
        | SessionEvent::SkillListing { text, .. } => count(text),
        SessionEvent::SkillBody {
            skill_name,
            content,
            ..
        } => count(skill_name) + count(content),
        SessionEvent::RewardObservation { .. } | SessionEvent::Unknown => 0,
        SessionEvent::AssistantMessage { text, .. } => count(text),
        SessionEvent::AssistantTextDelta { .. } => 0,
        SessionEvent::ToolCall { tool, input, .. } => count(tool) + count(&input.to_string()),
        SessionEvent::ToolResult { output, .. } => count(&output.to_string()),
        SessionEvent::Reasoning { .. }
        | SessionEvent::CompactionBoundary { .. }
        | SessionEvent::CacheBreak { .. }
        | SessionEvent::ContextRecall { .. }
        | SessionEvent::Summary { .. }
        | SessionEvent::PermissionAsked { .. }
        | SessionEvent::PermissionDecision { .. }
        | SessionEvent::TurnAborted { .. } => 0,
        SessionEvent::TruncationVerdict { .. } => 0,
        SessionEvent::WorktreeEnter { .. } | SessionEvent::WorktreeExit { .. } => 0,
        SessionEvent::NotificationInjected { summary, .. } => count(summary),
        SessionEvent::TurnUsage { .. }
        | SessionEvent::PromptFingerprint(_)
        | SessionEvent::HookSignal { .. }
        | SessionEvent::TurnStarted { .. }
        | SessionEvent::SubagentSpawn { .. }
        | SessionEvent::SubagentReturn { .. }
        | SessionEvent::ChildDelegated { .. }
        | SessionEvent::RunCompleted { .. }
        | SessionEvent::ModelStepTiming { .. }
        | SessionEvent::CacheDecisions { .. }
        | SessionEvent::PayloadFolds { .. }
        // The assembly skips these, so they add nothing to the model-visible
        // budget the estimator reports.
        | SessionEvent::CasModelView { .. }
        | SessionEvent::CasRead { .. }
        | SessionEvent::RecapAttempt { .. }
        | SessionEvent::AwayRecap { .. }
        | SessionEvent::ContextCleared { .. } => 0,
    }
}

#[cfg(test)]
mod tests;
