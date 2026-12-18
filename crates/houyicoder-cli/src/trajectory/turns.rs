//! Turn assembly: grouping the durable event stream into user turns and their
//! records.
//!
//! A turn is one user input. This module owns the accumulator that folds every
//! event of a turn — model calls, tool calls, delegations, context — into the
//! records and totals the trajectory view renders.

use std::collections::HashMap;

use super::view::{bracket_text, first_sentence, fmt_bytes, preview, preview_within};
use houyicoder_api::session::ChildCountBaseline;
use houyicoder_context::{EventId, SessionEvent, SessionLogEntry};
use houyicoder_protocol::llm::UsageProvenance;
use houyicoder_tui::state::TrajectoryTurnKey;
use houyicoder_tui::view::trajectory_pane::{
    ChildDelegation, CompactedBoundary, RecordOutcome, StorageRead, TrajectoryRecord,
    TrajectoryRecordKind, TrajectoryTurn, TurnBoundary,
};
use std::mem::take;

pub(super) mod agents;
pub(super) mod dispatch;
mod model;
pub(super) mod storage;
mod tools;

use storage::AssemblyFacts;

#[derive(Clone, Copy)]
pub(super) struct RecordAnchor {
    pub(super) offset: u64,
    pub(super) id: EventId,
}

#[derive(Clone, Copy)]
pub(super) struct RecordSpan {
    pub(super) open: RecordAnchor,
    pub(super) close: RecordAnchor,
}

/// What a fold keeps of each record.
///
/// The list draws one line per turn: it needs the turn's own facts and the
/// records' one-line summaries, not the thinking, input, and output a drill
/// shows. Keeping those for the list would hold a second copy of every tool
/// result and prompt in the window, so a fold says which of the two it is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FoldMode {
    /// The list: the turn's facts and the records' summaries.
    Summary,
    /// A drill: the records whole, with their thinking, input, and output.
    Records,
}

/// Accumulates one user turn: its records, its summed totals, and the
/// open model call, tool call, and delegation its later events attach to.
/// Reset at each turn boundary; flushed into the turn list when the next
/// user input arrives.
pub(super) struct TurnBuilder {
    /// Whether this fold keeps the record bodies.
    mode: FoldMode,
    /// When true in Summary mode, mark emitted records as body_deferred so
    /// level 2 fetches their full payloads lazily on demand.
    defer_bodies: bool,
    /// Byte offset of the event currently being folded, paired with
    /// record_spans so long turn level-2 drills seek directly to a record.
    current_anchor: Option<RecordAnchor>,
    record_spans: Vec<RecordSpan>,
    /// The event that opened this turn, kept as the durable identity.
    key: Option<TrajectoryTurnKey>,
    records: Vec<TrajectoryRecord>,
    boundary_before: Vec<TurnBoundary>,
    /// Compactions inside this turn's step.
    compactions: Vec<CompactedBoundary>,
    user_input: String,
    tokens_in: Option<u64>,
    tokens_out: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    reasoning_tokens: Option<u64>,
    /// Time this turn spent inside reasoning blocks, summed over calls that reported a span.
    reasoning_ms: Option<u64>,
    /// Which token counts the calls reported, AND-folded across calls and children.
    usage_provenance: UsageProvenance,
    models: Vec<String>,
    /// Every call's model in run order, repeats kept.
    model_chain: Vec<String>,
    /// The model the last accounted call ran on.
    last_call_model: Option<String>,
    efforts: Vec<String>,
    tool_count: usize,
    /// Model calls made in this turn, so each is numbered within it.
    model_calls: u32,
    /// Compactions that folded context in this turn, so each record is
    /// numbered within it.
    compaction_count: u32,
    tool_fail: usize,
    retries: usize,
    first_ts: Option<u64>,
    last_ts: u64,
    run_completed_ms: u64,
    /// Whether a model step is running. A compaction seen while true is in-turn.
    step_active: bool,
    success: bool,
    /// Index of the open model record, so its fields attach to one row.
    open_model: Option<usize>,
    /// Whether the open model record's summary is the tool list this assembly
    /// wrote, rather than reply or reasoning text that merely starts with one.
    model_tool_row: bool,
    /// A compaction awaiting its Summary record, paired with whether it ran in-step.
    pub(super) pending_compaction: Option<(CompactedBoundary, bool)>,
    /// The hook that just denied a tool call before it ran, carried to that
    /// call's row so one blocked call is one row naming who blocked it.
    pub(super) pending_block: Option<String>,
    /// Tool calls awaiting their result, keyed by call id.
    open_tools: HashMap<String, usize>,
    /// Permission asks awaiting their verdict, keyed by call id.
    permission_asks: HashMap<String, u64>,
    /// Time each call spent waiting for a permission verdict, keyed by call id.
    approval_waits: HashMap<String, u64>,
    /// Delegations awaiting their return, keyed by child session id.
    open_agents: HashMap<String, usize>,
    /// Spawn count per child session id within the open turn, so resumed
    /// delegations target their matching turn in the child log.
    child_spawn_counts: HashMap<String, usize>,
    /// The form the newest assembly took for each stored block, keyed by address.
    block_forms: HashMap<String, AssemblyFacts>,
    /// Records that name a stored result, by record index, with the call id
    /// that keys the reads of that result.
    stored_results: Vec<(usize, String)>,
    /// Reads this turn recorded, with the row each was written to.
    stored_reads: Vec<(usize, StorageRead)>,
    /// The block address behind each stored stream, looked up by catalog name.
    stream_blocks: HashMap<String, String>,
    /// The per-child tool-count baseline, preserved across turns so a resumed
    /// child's later turn counts only the growth since its prior cumulative.
    child_count_baseline: ChildCountBaseline,
    /// Input and cache-read tokens of the latest two non-compaction calls, so a
    /// cache-break event written before it carried metrics still names the
    /// uncached tokens and the previous input.
    prev_call_input: Option<u64>,
    last_call_input: Option<u64>,
    last_call_cache_read: Option<u64>,
}

impl TurnBuilder {
    pub(super) fn new(mode: FoldMode) -> Self {
        Self::new_with_count_baseline(mode, ChildCountBaseline::default())
    }

    /// A builder starting from a prior page's child tool-count baseline, so a
    /// child resumed across a page boundary counts only the growth since its
    /// prior cumulative rather than as a fresh first leg.
    pub(super) fn new_with_count_baseline(
        mode: FoldMode,
        child_count_baseline: ChildCountBaseline,
    ) -> Self {
        Self {
            mode,
            defer_bodies: false,
            current_anchor: None,
            record_spans: Vec::new(),
            key: None,
            records: Vec::new(),
            boundary_before: Vec::new(),
            compactions: Vec::new(),
            user_input: String::new(),
            tokens_in: None,
            tokens_out: None,
            cache_read: None,
            cache_write: None,
            reasoning_tokens: None,
            reasoning_ms: None,
            usage_provenance: UsageProvenance::ALL_REPORTED,
            models: Vec::new(),
            model_chain: Vec::new(),
            last_call_model: None,
            efforts: Vec::new(),
            tool_count: 0,
            model_calls: 0,
            compaction_count: 0,
            tool_fail: 0,
            retries: 0,
            first_ts: None,
            last_ts: 0,
            run_completed_ms: 0,
            step_active: false,
            success: true,
            open_model: None,
            model_tool_row: false,
            pending_compaction: None,
            pending_block: None,
            open_tools: HashMap::new(),
            permission_asks: HashMap::new(),
            approval_waits: HashMap::new(),
            open_agents: HashMap::new(),
            child_spawn_counts: HashMap::new(),
            block_forms: HashMap::new(),
            stored_results: Vec::new(),
            stored_reads: Vec::new(),
            stream_blocks: HashMap::new(),
            child_count_baseline,
            prev_call_input: None,
            last_call_input: None,
            last_call_cache_read: None,
        }
    }

    /// The child tool-count baseline as it stands, so a page that follows starts
    /// its first turn from what this page last counted.
    pub(super) fn child_count_baseline(&self) -> ChildCountBaseline {
        self.child_count_baseline.clone()
    }

    pub(super) fn set_defer_bodies(&mut self, defer: bool) {
        self.defer_bodies = defer;
    }

    pub(super) fn set_current_anchor(&mut self, anchor: RecordAnchor) {
        self.current_anchor = Some(anchor);
    }

    pub(super) fn note_span_end(&mut self, index: usize) {
        if let Some(anchor) = self.current_anchor
            && let Some(span) = self.record_spans.get_mut(index)
        {
            span.close = anchor;
        }
    }

    pub(super) fn take_record_spans(&mut self) -> Vec<RecordSpan> {
        take(&mut self.record_spans)
    }

    pub(super) fn records_len(&self) -> usize {
        self.records.len()
    }

    /// Open a turn on the event that opened it: the event is where the turn's
    /// identity comes from, so the two cannot disagree.
    fn reset(
        &mut self,
        opening: &SessionLogEntry,
        user_input: String,
        boundaries: Vec<TurnBoundary>,
    ) {
        self.key = Some(TrajectoryTurnKey::from_opening_event(
            &opening.id.to_string(),
        ));
        let ts = opening.ts;
        self.records.clear();
        self.record_spans.clear();
        self.boundary_before = boundaries;
        self.compactions.clear();
        self.user_input = user_input;
        self.tokens_in = None;
        self.tokens_out = None;
        self.cache_read = None;
        self.cache_write = None;
        self.reasoning_tokens = None;
        self.reasoning_ms = None;
        self.usage_provenance = UsageProvenance::ALL_REPORTED;
        self.models.clear();
        self.model_chain.clear();
        self.last_call_model = None;
        self.efforts.clear();
        self.tool_count = 0;
        self.model_calls = 0;
        self.compaction_count = 0;
        self.tool_fail = 0;
        self.retries = 0;
        self.first_ts = Some(ts);
        self.last_ts = ts;
        self.run_completed_ms = 0;
        self.step_active = false;
        self.success = true;
        self.open_model = None;
        self.model_tool_row = false;
        self.pending_compaction = None;
        self.pending_block = None;
        self.open_tools.clear();
        self.permission_asks.clear();
        self.approval_waits.clear();
        self.open_agents.clear();
        self.child_spawn_counts.clear();
        self.block_forms.clear();
        self.stored_results.clear();
        self.stored_reads.clear();
        self.stream_blocks.clear();
        self.prev_call_input = None;
        self.last_call_input = None;
        self.last_call_cache_read = None;
    }

    /// Whether an event has opened a turn in this builder.
    pub(super) fn is_open(&self) -> bool {
        self.key.is_some()
    }

    /// Whether a model step is running in this turn right now. False when the
    /// step ended in RunCompleted or TurnAborted, and false before the first
    /// TurnStarted of a turn.
    pub(super) fn step_active(&self) -> bool {
        self.step_active
    }

    /// Mark a model step as running or ended, so a compaction seen at the
    /// boundary can be told from one inside the step.
    pub(super) fn set_step_active(&mut self, active: bool) {
        self.step_active = active;
    }

    /// Record a compaction inside this turn.
    pub(super) fn add_compaction(&mut self, b: CompactedBoundary) {
        self.compactions.push(b);
    }

    /// Adjust the open turn's tool and failure counts by a signed delta,
    /// used when a changed child-count baseline recomputes without re-fold.
    pub(super) fn adjust_counts(&mut self, calls_delta: i64, fails_delta: i64) {
        self.tool_count = (self.tool_count as i64 + calls_delta).max(0) as usize;
        self.tool_fail = (self.tool_fail as i64 + fails_delta).max(0) as usize;
    }

    /// Open a turn on the event that opened it.
    ///
    /// A window can start mid-run, where the first event is content rather
    /// than a user input. That event is still the turn's identity.
    pub(super) fn open(&mut self, opening: &SessionLogEntry, boundaries: Vec<TurnBoundary>) {
        self.reset(opening, String::new(), boundaries);
    }

    /// True once this turn has reported usage. The first usage of a turn is
    /// where a switch between turns becomes visible, since the model id only
    /// appears in the usage event.
    fn has_usage(&self) -> bool {
        self.tokens_in.is_some()
    }

    /// Offset of a durable timestamp from this turn's first event.
    fn offset(&self, ts: u64) -> u64 {
        ts.saturating_sub(self.first_ts.unwrap_or(ts))
    }

    fn touch(&mut self, ts: u64) {
        if self.first_ts.is_none() {
            self.first_ts = Some(ts);
        }
        self.last_ts = self.last_ts.max(ts);
    }

    /// Append a record and return its index.
    fn push(&mut self, record: TrajectoryRecord) -> usize {
        self.records.push(record);
        if let Some(anchor) = self.current_anchor {
            self.record_spans.push(RecordSpan {
                open: anchor,
                close: anchor,
            });
        }
        self.records.len() - 1
    }

    fn record(
        &self,
        kind: TrajectoryRecordKind,
        name: Option<String>,
        summary: String,
        ts: u64,
    ) -> TrajectoryRecord {
        // Context, memory, and compaction rows are facts that already
        // happened; an error row marks a turn that was stopped, or, through
        // the hook path, work a hook blocked. Neither is a failed execution. A tool, agent, or model
        // call is only pending until its completion lands.
        let outcome = match kind {
            TrajectoryRecordKind::Error => RecordOutcome::Stopped,
            TrajectoryRecordKind::Tool
            | TrajectoryRecordKind::Agent
            | TrajectoryRecordKind::Model => RecordOutcome::Pending,
            TrajectoryRecordKind::Context
            | TrajectoryRecordKind::Memory
            | TrajectoryRecordKind::Cache
            | TrajectoryRecordKind::Hook
            | TrajectoryRecordKind::Compaction
            | TrajectoryRecordKind::Storage => RecordOutcome::Ok,
        };
        TrajectoryRecord {
            kind,
            name,
            ordinal: 0,
            summary,
            start_ms: self.offset(ts),
            duration_ms: 0,
            duration_measured: false,
            outcome,
            thinking: None,
            input: None,
            output: None,
            usage: None,
            timing: None,
            retries: 0,
            model_switch_from: None,
            storage: None,
            body_deferred: self.defer_bodies,
            failures: 0,
            child_delegation: None,
        }
    }

    /// Open a model call. A call already open (a provider retry inside the same
    /// round trip) is reused rather than duplicated.
    fn open_model_call(&mut self, model: Option<String>, ts: u64) {
        self.touch(ts);
        self.model_calls += 1;
        let ordinal = self.model_calls;
        let name = model.clone();
        let index = self.push(self.record(TrajectoryRecordKind::Model, name, String::new(), ts));
        self.records[index].ordinal = ordinal;
        self.open_model = Some(index);
        self.model_tool_row = false;
    }

    fn current_model_index(&mut self, ts: u64) -> usize {
        match self.open_model {
            Some(i) => i,
            None => {
                self.open_model_call(None, ts);
                self.open_model.unwrap_or(0)
            }
        }
    }

    /// Set a record's input, when this fold keeps the record bodies.
    pub(super) fn set_input(&mut self, index: usize, text: String) {
        if self.mode == FoldMode::Records {
            self.records[index].input = Some(text);
        }
    }

    /// Set a record's output, when this fold keeps the record bodies.
    pub(super) fn set_output(&mut self, index: usize, text: String) {
        if self.mode == FoldMode::Records {
            self.records[index].output = Some(text);
        }
    }

    /// Append a hook record with the text the detail shows. The row keeps a
    /// preview; the full verdict reason is what a drill opens.
    pub(super) fn push_hook(
        &mut self,
        kind: TrajectoryRecordKind,
        name: Option<String>,
        summary: String,
        full: &str,
        ts: u64,
    ) {
        self.touch(ts);
        let mut record = self.record(kind, name, summary, ts);
        if kind == TrajectoryRecordKind::Error {
            record.outcome = RecordOutcome::Blocked;
        }
        if self.mode == FoldMode::Records {
            record.output = Some(full.to_string());
        }
        self.push(record);
    }

    /// Append a record for a turn-level signal: an abort, a compaction, or a
    /// hook verdict. These carry no completion of their own.
    fn push_signal(
        &mut self,
        kind: TrajectoryRecordKind,
        name: Option<String>,
        text: &str,
        ts: u64,
    ) {
        self.touch(ts);
        let mut record = self.record(kind, name, preview(text), ts);
        // The row carries a preview; the detail shows what happened. Without
        // this a cache break or a compaction opens onto an empty body.
        if self.mode == FoldMode::Records {
            record.output = Some(text.to_string());
        }
        self.push(record);
    }

    /// Append the record a compaction summary belongs to. Both in-step and
    /// between-turn boundaries attach their token bracket and checkpoint to the
    /// drill body, while only an in-step fold is numbered among the turn's folds
    /// so the timeline agrees with the row's compact count.
    pub(super) fn push_compaction_record(&mut self, text: &str, ts: u64) {
        // The pass runs between the last logged event and its boundary, and
        // nothing else is logged while it runs, so that gap is its duration.
        let started = self.last_ts;
        self.touch(ts);
        let pending = self.pending_compaction.take();
        let bracket = pending
            .as_ref()
            .map(|(c, _)| bracket_text(c.pre_tokens, c.post_tokens));
        let recap = first_sentence(text);
        let summary = match &bracket {
            Some(b) => format!("{b} · {recap}"),
            None => recap,
        };
        let mut record = self.record(
            TrajectoryRecordKind::Compaction,
            None,
            preview(&summary),
            ts,
        );
        if pending.as_ref().is_some_and(|(_, in_step)| *in_step) {
            self.compaction_count += 1;
            record.ordinal = self.compaction_count;
        }
        if let Some(ms) = pending.as_ref().and_then(|(c, _)| c.duration_ms) {
            record.start_ms = self.offset(ts.saturating_sub(ms));
            record.duration_ms = ms;
            record.duration_measured = true;
        } else if pending.is_some() && self.first_ts.is_some_and(|first| first <= started) {
            record.start_ms = self.offset(started);
            record.duration_ms = ts.saturating_sub(started);
            record.duration_measured = true;
        }
        if self.mode == FoldMode::Records {
            record.output = Some(match (&pending, &bracket) {
                (Some((c, _)), Some(b)) => {
                    format!("checkpoint {} · {b}\n\n{text}", c.checkpoint_id)
                }
                (_, Some(b)) => format!("{b}\n\n{text}"),
                (_, None) => text.to_string(),
            });
        }
        self.push(record);
    }

    /// What the row is titled: the prompt, or the first record's summary for a
    /// turn whose prompt is not in the log. Derived where the records are.
    fn title(&self) -> String {
        let text = if !self.user_input.trim().is_empty() {
            self.user_input.clone()
        } else {
            match self.records.first() {
                Some(first) if !first.summary.trim().is_empty() => first.summary.clone(),
                _ => return "(no input)".to_string(),
            }
        };
        preview(&text)
    }

    /// The open turn as it stands, without closing it.
    ///
    /// A fold that redraws a turn while more events arrive needs its facts
    /// without giving up the accumulators those events attach to.
    pub(super) fn snapshot(&self, n: usize) -> Option<TrajectoryTurn> {
        let key = self.key.as_ref()?;
        // A delegation with no return in this window stays open: keep it
        // visible with no duration rather than inventing an end.
        let wall_ms = self
            .last_ts
            .saturating_sub(self.first_ts.unwrap_or(self.last_ts));
        Some(TrajectoryTurn {
            n,
            key: key.clone(),
            title: self.title(),
            boundary_before: self.boundary_before.clone(),
            compactions: self.compactions.clone(),
            tokens_in: self.tokens_in.map(|v| v as usize),
            tokens_out: self.tokens_out.map(|v| v as usize),
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            usage_provenance: self.usage_provenance,
            models: self.models.clone(),
            model_chain: self.model_chain.clone(),
            efforts: self.efforts.clone(),
            reasoning_tokens: self.reasoning_tokens.map(|v| v as usize),
            reasoning_ms: self.reasoning_ms,
            tool_count: self.tool_count,
            tool_fail: self.tool_fail,
            retries: self.retries,
            // The turn's wall time is its own event span, which is what the
            // user waited. RunCompleted is a coarser second-resolution figure
            // from the run leg, used only when it reaches further.
            duration_ms: wall_ms.max(self.run_completed_ms),
            success: self.success,
        })
    }

    /// Close the open turn: hand back what it holds and leave the builder
    /// unopened, so the next event opens the next turn.
    pub(super) fn finalize(
        &mut self,
        n: usize,
    ) -> Option<(TrajectoryTurn, TrajectoryTurnKey, Vec<TrajectoryRecord>)> {
        self.resolve_storage();
        let turn = self.snapshot(n)?;
        let key = self.key.take()?;
        let records = take(&mut self.records);
        self.first_ts = None;
        Some((turn, key, records))
    }

    /// Close the open turn into a list, the way a one-shot fold does.
    ///
    /// The pushed turn carries the facts a row needs, and the records are what
    /// a drill asks for, so the caller decides whether to keep them. A builder
    /// that never opened has no turn to flush.
    pub(super) fn flush(
        &mut self,
        turns: &mut Vec<TrajectoryTurn>,
        n: usize,
    ) -> Option<(TrajectoryTurnKey, Vec<TrajectoryRecord>)> {
        let (turn, key, records) = self.finalize(n)?;
        turns.push(turn);
        Some((key, records))
    }
}
