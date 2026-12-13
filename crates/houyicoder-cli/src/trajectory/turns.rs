//! Turn assembly: grouping the durable event stream into user turns and their
//! records.
//!
//! A turn is one user input. This module owns the accumulator that folds every
//! event of a turn — model calls, tool calls, delegations, context — into the
//! records and totals the trajectory view renders.

use std::collections::HashMap;

use super::view::{bracket_text, preview};
use houyicoder_api::session::{ChildCountBaseline, is_unmeasured_recovery_usage};
use houyicoder_context::{SessionEvent, SessionLogEntry};
use houyicoder_protocol::llm::UsageProvenance;
use houyicoder_tui::result_body::extract_body;
use houyicoder_tui::state::TrajectoryTurnKey;
use houyicoder_tui::view::trajectory_pane::{
    CompactedBoundary, EventTiming, EventUsage, RecordOutcome, StorageRead, TrajectoryRecord,
    TrajectoryRecordKind, TrajectoryTurn, TurnBoundary,
};
use std::mem::take;

pub(super) mod agents;
pub(super) mod dispatch;
pub(super) mod storage;

use storage::AssemblyFacts;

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
    /// A compaction awaiting its Summary record, paired with whether it ran in-step.
    pub(super) pending_compaction: Option<(CompactedBoundary, bool)>,
    /// Tool calls awaiting their result, keyed by call id.
    open_tools: HashMap<String, usize>,
    /// Delegations awaiting their return, keyed by child session id.
    open_agents: HashMap<String, usize>,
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
            pending_compaction: None,
            open_tools: HashMap::new(),
            open_agents: HashMap::new(),
            block_forms: HashMap::new(),
            stored_results: Vec::new(),
            stored_reads: Vec::new(),
            stream_blocks: HashMap::new(),
            child_count_baseline,
        }
    }

    /// The child tool-count baseline as it stands, so a page that follows starts
    /// its first turn from what this page last counted.
    pub(super) fn child_count_baseline(&self) -> ChildCountBaseline {
        self.child_count_baseline.clone()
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
        self.pending_compaction = None;
        self.open_tools.clear();
        self.open_agents.clear();
        self.block_forms.clear();
        self.stored_results.clear();
        self.stored_reads.clear();
        self.stream_blocks.clear();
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
        // happened; an error row is a failure marker. A tool, agent, or model
        // call is only pending until its completion lands.
        let outcome = match kind {
            TrajectoryRecordKind::Error => RecordOutcome::Failed,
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
            outcome,
            thinking: None,
            input: None,
            output: None,
            usage: None,
            timing: None,
            retries: 0,
            model_switch_from: None,
            storage: None,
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

    /// Fold the assistant's reply and thinking into the open model call.
    fn attach_assistant(&mut self, text: &str, thinking: &Option<String>, ts: u64) {
        self.touch(ts);
        let index = self.current_model_index(ts);
        let record = &mut self.records[index];
        if !text.is_empty() {
            record.summary = preview(text);
            if self.mode == FoldMode::Records {
                record.output = Some(text.to_string());
            }
            // A reply means the call completed; without this a call that never
            // recorded timing would stay pending forever.
            record.outcome = RecordOutcome::Ok;
        }
        if let Some(t) = thinking
            && !t.is_empty()
        {
            if self.mode == FoldMode::Records {
                record.thinking = Some(t.clone());
            }
            if record.summary.is_empty() {
                record.summary = preview(t);
            }
        }
    }

    /// Fold a streamed reasoning chunk into the open model call.
    fn attach_reasoning(&mut self, text: &str, ts: u64) {
        self.touch(ts);
        let index = self.current_model_index(ts);
        let record = &mut self.records[index];
        match &mut record.thinking {
            Some(existing) => existing.push_str(text),
            None => {
                if self.mode == FoldMode::Records {
                    record.thinking = Some(text.to_string());
                }
            }
        }
        if record.summary.is_empty() {
            record.summary = preview(text);
        }
    }

    fn attach_timing(
        &mut self,
        total_ms: u64,
        ttft_ms: Option<u64>,
        decode_ms: Option<u64>,
        reasoning_ms: Option<u64>,
        response_ms: Option<u64>,
        ts: u64,
    ) {
        self.touch(ts);
        let index = self.current_model_index(ts);
        // Each call states its own reasoning span or none; the turn's figure
        // is the sum of the ones that did, so a call that reported nothing
        // leaves the total a floor rather than zeroing it.
        if let Some(ms) = reasoning_ms {
            self.reasoning_ms = Some(self.reasoning_ms.unwrap_or(0) + ms);
        }
        self.records[index].outcome = RecordOutcome::Ok;
        self.records[index].timing = Some(EventTiming {
            total_ms,
            ttft_ms,
            decode_ms,
            reasoning_ms,
            response_ms,
        });
        // A model call's own span is the honest bar width for that row.
        if self.records[index].duration_ms == 0 {
            self.records[index].duration_ms = total_ms;
        }
    }

    /// Sum one model call's usage into the turn and onto the call's own record.
    fn apply_usage(&mut self, ev: &SessionEvent, ts: u64) {
        let SessionEvent::TurnUsage {
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_write_input_tokens,
            reasoning_tokens,
            model: ev_model,
            effort,
            recovery,
            input_reported,
            cache_read_reported,
            cache_write_reported,
            compaction,
            ..
        } = ev
        else {
            return;
        };
        // A compaction pass spends the session's account, which the session
        // totals fold; it is not this turn's call, so the turn keeps its own.
        if *compaction {
            return;
        }
        self.touch(ts);
        let unmeasured_recovery = is_unmeasured_recovery_usage(ev);
        let call_provenance = UsageProvenance {
            input_reported: *input_reported,
            cache_read_reported: *cache_read_reported,
            cache_write_reported: *cache_write_reported,
        };
        if !unmeasured_recovery {
            self.tokens_in = Some(self.tokens_in.unwrap_or(0) + *input_tokens);
            self.tokens_out = Some(self.tokens_out.unwrap_or(0) + *output_tokens);
            self.cache_read = Some(self.cache_read.unwrap_or(0) + *cache_read_input_tokens);
            self.cache_write = Some(self.cache_write.unwrap_or(0) + *cache_write_input_tokens);
            self.reasoning_tokens = Some(self.reasoning_tokens.unwrap_or(0) + *reasoning_tokens);
            self.usage_provenance = self.usage_provenance.merge(call_provenance);
        }
        // The model this call ran on, compared with the one the turn used
        // before it, so a switch inside one user turn is a stated fact on the
        // call that switched rather than a silent change of the name column.
        let prior_model = self.last_call_model.clone();
        if !ev_model.is_empty() && !self.models.contains(ev_model) {
            self.models.push(ev_model.clone());
        }
        if !ev_model.is_empty() && self.model_chain.last().is_none_or(|last| last != ev_model) {
            self.model_chain.push(ev_model.clone());
        }
        if !ev_model.is_empty() {
            self.last_call_model = Some(ev_model.clone());
        }
        if let Some(e) = effort
            && !self.efforts.contains(e)
        {
            self.efforts.push(e.clone());
        }
        if *recovery {
            self.retries += 1;
        }

        let index = self.current_model_index(ts);
        let record = &mut self.records[index];
        if record.name.is_none() && !ev_model.is_empty() {
            record.name = Some(ev_model.clone());
            if let Some(prior) = prior_model.filter(|prior| prior != ev_model) {
                record.model_switch_from = Some(prior);
            }
        }
        // A provider retry reuses this record, so its usage accumulates the
        // same way the turn's does; overwriting would drop the retry's cost
        // from the call that caused it. The record's own completeness folds
        // the same way: no prior account means this call's answer decides.
        if !unmeasured_recovery {
            let (prior, record_provenance) = match record.usage {
                Some(held) => (held, held.provenance.merge(call_provenance)),
                None => (EventUsage::default(), call_provenance),
            };
            record.usage = Some(EventUsage {
                input: Some(prior.input.unwrap_or(0) + *input_tokens),
                output: Some(prior.output.unwrap_or(0) + *output_tokens),
                cache_read: Some(prior.cache_read.unwrap_or(0) + *cache_read_input_tokens),
                cache_write: Some(prior.cache_write.unwrap_or(0) + *cache_write_input_tokens),
                reasoning: Some(prior.reasoning.unwrap_or(0) + *reasoning_tokens),
                provenance: record_provenance,
            });
        }
        if *recovery {
            record.retries += 1;
        }
    }

    /// Open a tool record. The matching result completes this same record, so
    /// one tool call is one row from call to result.
    fn begin_tool(&mut self, call_id: &str, tool: &str, input: &serde_json::Value, ts: u64) {
        self.touch(ts);
        self.tool_count += 1;
        let ordinal = self.tool_count;
        let index = self.push(self.record(
            TrajectoryRecordKind::Tool,
            Some(tool.to_string()),
            format!("{tool}({})", preview(&input.to_string())),
            ts,
        ));
        self.records[index].ordinal = ordinal as u32;
        if self.mode == FoldMode::Records {
            self.records[index].input = Some(input.to_string());
        }
        self.open_tools.insert(call_id.to_string(), index);
    }

    fn finish_tool(
        &mut self,
        call_id: &str,
        output: &serde_json::Value,
        duration_ms: u64,
        failed: bool,
        ts: u64,
    ) {
        self.touch(ts);
        // Format the tool output the same way the transcript does — a failed
        // command shows its exit code and stderr, an edit shows its diff
        // summary. One rendering path for tool results, not two that drift.
        let body = extract_body(&output.to_string());
        let index = match self.open_tools.remove(call_id) {
            Some(index) => index,
            // A result whose call sits outside the loaded window: show the
            // result on its own row rather than dropping it silently.
            None => {
                self.tool_count += 1;
                self.push(self.record(TrajectoryRecordKind::Tool, None, preview(&body), ts))
            }
        };
        let record = &mut self.records[index];
        record.summary = preview(&body);
        if self.mode == FoldMode::Records {
            record.output = Some(body);
        }
        record.duration_ms = duration_ms;
        record.outcome = if failed {
            RecordOutcome::Failed
        } else {
            RecordOutcome::Ok
        };
        if failed {
            self.tool_fail += 1;
        }
        // What the store kept of this result travels with the row even though
        // the bounded text reads as the whole answer, and the block each
        // stream lives in is what a later read names.
        if let Some(stored) = storage::of_result(call_id, output) {
            self.records[index].storage = Some(stored.fact);
            self.stored_results.push((index, call_id.to_string()));
            for (result_id, hash) in stored.streams {
                self.stream_blocks.insert(result_id, hash);
            }
        }
    }

    /// Drop the record a delegation's trigger call opened.
    pub(super) fn drop_tool(&mut self, call_id: &str) -> bool {
        let Some(index) = self.open_tools.remove(call_id) else {
            return false;
        };
        self.records.remove(index);
        self.tool_count = self.tool_count.saturating_sub(1);
        // The records after it move down, so the indices held for the calls
        // still open move with them.
        for other in self.open_tools.values_mut() {
            if *other > index {
                *other -= 1;
            }
        }
        for other in self.open_agents.values_mut() {
            if *other > index {
                *other -= 1;
            }
        }
        self.stored_results.retain(|(other, _)| *other != index);
        for (other, _) in &mut self.stored_results {
            if *other > index {
                *other -= 1;
            }
        }
        self.stored_reads.retain(|(other, _)| *other != index);
        for (other, _) in &mut self.stored_reads {
            if *other > index {
                *other -= 1;
            }
        }
        if let Some(open) = self.open_model.as_mut()
            && *open > index
        {
            *open -= 1;
        }
        true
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
        self.touch(ts);
        let pending = self.pending_compaction.take();
        let bracket = pending
            .as_ref()
            .map(|(c, _)| bracket_text(c.pre_tokens, c.post_tokens));
        let summary = bracket
            .as_ref()
            .map_or_else(|| text.to_string(), |b| format!("{b} · {text}"));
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
