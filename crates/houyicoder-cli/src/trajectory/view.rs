//! Trajectory view assembly from durable session events.
//!
//! Groups SessionLogEntry records into turns and builds the TrajectoryView
//! rendered by the /trajectory pane. Keeps log reads and turn grouping in the
//! CLI layer so the TUI stays a presentation-only consumer.

use std::collections::{HashMap, HashSet};

use super::turns::{self, FoldMode};

use houyicoder_api::session;
use houyicoder_api::session::ChildCountBaseline;
use houyicoder_context::{SessionEvent, SessionLogEntry};
use houyicoder_core::agent::multi_agent::aggregate_subagent_usage;
use houyicoder_protocol::llm::{UsageProvenance, count_visible};
use houyicoder_protocol::tool::{DELEGATION_TOOL, retained_command};
use houyicoder_protocol::tool::{call_result_failed, delegation_failed, failure_rule_input};
use houyicoder_tui::state::TrajectoryTurnKey;
use houyicoder_tui::view::trajectory_pane::{
    RecapSpend, SessionTiming, SubagentUsage, TrajectoryRecord, TrajectoryRow, TrajectoryTurn,
    TrajectoryView, TrajectoryViewState, TurnBoundary, token_bracket,
};
use serde_json::Value;
use std::mem::take;
use turns::TurnBuilder;
use turns::dispatch::apply_turn_boundary;
use turns::dispatch::apply_turn_content;

/// Minimal tool input needed to distinguish semantic shell exits from errors.
/// Do not retain write bodies or other unrelated tool input in this index.
pub(super) type CallIndex = HashMap<String, (String, Option<String>)>;

mod page_fold;

#[cfg(test)]
mod tests;

/// One line of preview text for an event (truncated so the L1 row stays one
/// line). The L2 detail carries the full content separately.
pub(super) fn preview(s: &str) -> String {
    preview_within(s, 160)
}

/// A one-line preview bounded to the given character count, so a caller that
/// appends a suffix can reserve room for it before truncating.
pub(super) fn preview_within(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(max + 1);
    let mut count = 0;
    let mut pending_space = false;
    let mut truncated = false;
    for c in s.chars() {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if c.is_control() {
            continue;
        }
        if pending_space {
            if count >= max {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max {
            truncated = true;
            break;
        }
        out.push(c);
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

/// The token bracket a record states, with the share the fold reclaimed, or a
/// question mark when neither count was recorded. A record names the unknown
/// explicitly where a separator line omits it.
pub(super) fn bracket_text(pre_tokens: u64, post_tokens: u64) -> String {
    let Some(bracket) = token_bracket(pre_tokens, post_tokens) else {
        return String::from("?");
    };
    if pre_tokens == 0 || post_tokens >= pre_tokens {
        return bracket;
    }
    let reclaimed = 100.0 * (pre_tokens - post_tokens) as f64 / pre_tokens as f64;
    format!("{bracket} (-{reclaimed:.1}%)")
}

/// The first sentence of a compaction summary for the one-line row: the text
/// up to the first sentence break or line end, bounded like a preview.
pub(super) fn first_sentence(text: &str) -> String {
    let trimmed = text.trim();
    let line = trimmed.split('\n').next().unwrap_or(trimmed);
    let end = line.find(". ").map_or(line.len(), |i| i + 1);
    preview(&line[..end])
}

/// Index every tool call by its call id. Its own pass, because a result and
/// its call need not sit in the same turn, so the index must be complete
/// before the first result is judged.
fn index_calls(events: &[SessionLogEntry]) -> CallIndex {
    let mut calls = CallIndex::new();
    for ev in events {
        note_call(&mut calls, ev);
    }
    calls
}

/// Note a tool call in the index, so a later result can name the tool it
/// answers and the input it was given.
pub(in crate::trajectory) fn note_call(calls: &mut CallIndex, ev: &SessionLogEntry) {
    if let SessionEvent::ToolCall {
        call_id,
        tool,
        input,
    } = &ev.event
    {
        // The same reduction the session summary keeps, so both read one rule.
        let command = input
            .get("command")
            .and_then(Value::as_str)
            .and_then(retained_command);
        calls.insert(call_id.clone(), (tool.clone(), command));
    }
}

/// Note a delegation's trigger call.
///
/// A spawn claims the delegation call it was issued from, so the row that call
/// opened is not also drawn as a plain tool call. The unclaimed stack carries
/// across events: a spawn answers a call that may sit in an earlier one.
pub(in crate::trajectory) fn note_spawned(
    spawned: &mut HashSet<String>,
    unclaimed: &mut Vec<String>,
    ev: &SessionLogEntry,
) -> Option<String> {
    match &ev.event {
        SessionEvent::ToolCall { call_id, tool, .. } if tool == DELEGATION_TOOL => {
            unclaimed.push(call_id.clone());
            None
        }
        SessionEvent::SubagentSpawn { trigger_source, .. } => {
            let claimed = match trigger_source.strip_prefix("model:") {
                Some(id) => Some(id.to_string()),
                None => unclaimed.pop(),
            };
            if let Some(id) = claimed.as_ref() {
                spawned.insert(id.clone());
                unclaimed.retain(|c| c != id);
            }
            claimed
        }
        _ => None,
    }
}

/// The tool calls that a delegation was spawned from, by call id.
///
/// A model delegation is issued as a tool call, and the spawn records that call
/// as its trigger. The turn shows one Agent record for the delegation, so the
/// underlying tool call must not also appear as a Tool record: the same work
/// counted twice, once as the mechanism and once as the delegation.
///
/// A spawn written before the trigger field existed carries an empty source,
/// which a replay reads as a model trigger. Those spawns are matched by
/// position instead: a spawn immediately follows the call it came from, so it
/// claims the newest delegation call not already claimed by another spawn.
///
/// Whether a tool result records a failure, decided by the same judgment the
/// transcript chip uses.
///
/// The pane and the transcript describe one event, so they must not reach
/// opposite verdicts about it. Testing only for an error key does: a shell
/// command that exits non-zero reports the failure in exit_code and success,
/// and carries no error key at all (that key marks a tool-infrastructure
/// failure, not a command that ran and failed). Under the error-key test a
/// failed command was counted as a success here while the transcript painted
/// it red, and the pane's failure total could read zero for a session in
/// which every command failed. The shared rule also carries the semantic-exit
/// exception, so grep finding no matches stays a success in both places.
pub(super) fn result_failed(output: &Value, call_id: &str, calls: &CallIndex) -> bool {
    let (tool, command) = match calls.get(call_id) {
        Some((tool, command)) => (tool.as_str(), command.as_deref()),
        // No matching call (a result whose call frame is outside this log
        // slice): judge on the output alone, which the shared rule reads as
        // the plain error-or-success case.
        None => ("", None),
    };
    call_result_failed(output, tool, &failure_rule_input(command))
}

/// The pane's copy of a delegated account. Both read paths build it here so a
/// figure added to the record reaches every view instead of being carried by
/// one path and dropped by the other.
pub(crate) fn to_subagent_usage(spend: session::SubagentUsage) -> SubagentUsage {
    SubagentUsage {
        calls: spend.calls,
        unmeasured: spend.unmeasured_calls,
        input: spend.input_tokens,
        output: spend.output_tokens,
        cache_read: spend.cache_read_input_tokens,
        provenance: spend.provenance,
    }
}

/// The pane's copy of a recap account, by the same rule.
pub(crate) fn to_recap_spend(spend: session::RecapSpend) -> RecapSpend {
    RecapSpend {
        calls: spend.calls,
        unmeasured: spend.unmeasured_calls,
        input: spend.input_tokens,
        output: spend.output_tokens,
        cache_read: spend.cache_read_input_tokens,
        duration_ms: spend.duration_ms,
        provenance: spend.provenance,
    }
}

fn build_summary(
    rows: Vec<TrajectoryRow>,
    acc: &AccTotals,
    model: &str,
    hidden_turns: usize,
) -> TrajectoryView {
    // The session's economic account is what the whole session spent: the
    // parent's own calls plus every delegated child's and every recap's. A
    // child that reported no usage leaves the total unknown rather than
    // understated, and so does a recap.
    let subagent_usage = (acc.subagent.calls > 0).then_some(acc.subagent);
    let recap_usage = (acc.recap.calls > 0).then_some(acc.recap);
    // A turn interrupted before the model answered, or a child that ended
    // without producing a call, spent no tokens the runner could measure. The
    // measured turns still sum to a real figure, so the totals are shown
    // whenever any usage was reported rather than cleared to unknown by the
    // silent turns. Only a session with no usage events at all reads as
    // unknown.
    let any_unknown = acc.usage_events == 0;
    let total_turns = rows.len() + hidden_turns;
    let distinct_models: Vec<&str> = acc.models.iter().map(String::as_str).collect();
    let header_model = match distinct_models.len() {
        0 => model.to_string(),
        1 => distinct_models[0].to_string(),
        n => format!("{n} models"),
    };
    let total_cache_read = acc.cache_read + acc.subagent.cache_read + acc.recap.cache_read;
    // The account's completeness is one fact: the parent's turns, every child,
    // and every recap were folded by the same rule, so a reader asks this field
    // whether a share is claimable instead of combining the parts itself.
    let usage_provenance = acc
        .usage_provenance
        .unwrap_or(UsageProvenance::ALL_REPORTED)
        .merge(acc.subagent.provenance)
        .merge(acc.recap.provenance);
    let (ttft_avg_ms, ttft_p95_ms, ttft_p99_ms) = if acc.ttfts.is_empty() {
        (None, None, None)
    } else {
        let mut sorted = acc.ttfts.clone();
        sorted.sort_unstable();
        let avg = sorted.iter().sum::<u64>() / sorted.len() as u64;
        let p95_idx = ((sorted.len() as f64 * 0.95).ceil() as usize).saturating_sub(1);
        let p99_idx = ((sorted.len() as f64 * 0.99).ceil() as usize).saturating_sub(1);
        (Some(avg), Some(sorted[p95_idx]), Some(sorted[p99_idx]))
    };
    let decode_tok_per_sec = if acc.decode_ms > 0 && acc.decode_tokens > 0 {
        Some(acc.decode_tokens as f64 / (acc.decode_ms as f64 / 1000.0))
    } else {
        None
    };
    // One typed summary for every surface that reports session latency.
    let session_timing = SessionTiming {
        ttft_samples: acc.ttfts.len(),
        ttft_avg_ms,
        ttft_p95_ms,
        ttft_p99_ms,
        decode_samples: acc.decode_samples,
        decode_tok_per_sec,
        model_ms: acc.model_ms,
        tool_ms: acc.tool_ms,
    };

    TrajectoryView {
        session_id: String::new(),
        model: header_model,
        total_turns,
        models_used: acc.models.len(),
        tokens_in: if any_unknown {
            None
        } else {
            Some((acc.total_in + acc.subagent.input + acc.recap.input) as usize)
        },
        tokens_out: if any_unknown {
            None
        } else {
            Some((acc.total_out + acc.subagent.output + acc.recap.output) as usize)
        },
        cache_read: count_visible(total_cache_read, usage_provenance.cache_read_reported)
            .then_some(total_cache_read),
        usage_provenance,
        failures: acc.failures,
        tool_calls: acc.tool_calls,
        duration_ms: acc.duration_ms,
        timing: session_timing,
        hidden_turns,
        // A whole-log fold ends at the newest turn, so nothing newer is
        // held back.
        newer_hidden: 0,
        history_generation: 0,
        subagent_usage,
        recap_usage,
        state: TrajectoryViewState::Ready,
        skipped_records: 0,
        rows,
    }
}

/// Session-wide accumulator: token totals for the header plus the timing
/// samples the header percentiles are computed from.
#[derive(Default)]
struct AccTotals {
    total_in: u64,
    total_out: u64,
    failures: usize,
    tool_calls: usize,
    /// Model ids the whole log used, not only the window's.
    models: HashSet<String>,
    ttfts: Vec<u64>,
    decode_samples: usize,
    decode_tokens: u64,
    decode_ms: u64,
    model_ms: u64,
    tool_ms: u64,
    cache_read: u64,
    /// Which counts the endpoints reported, folded across the log. None before
    /// any turn reported usage; a turn written before the flags existed reads
    /// as unknown, not as the all-reported identity.
    usage_provenance: Option<UsageProvenance>,
    /// The sum of each turn's own span, agreeing with the turn rows. None when
    /// the log carried no event to measure.
    duration_ms: Option<u64>,
    /// Whole-log counts, so a completeness check cannot be fooled by the page.
    usage_events: usize,
    turns: usize,
    /// What the session's delegated children spent, from the shared aggregator.
    subagent: SubagentUsage,
    /// What the session's recaps spent.
    recap: RecapSpend,
}

/// Fold one timing event into the session's latency samples. Tool durations are
/// counted where the failures are, so they are not added here as well.
fn process_event_timing(ev: &SessionEvent, acc: &mut AccTotals) {
    if let SessionEvent::ModelStepTiming {
        total_ms,
        ttft_ms,
        decode_ms: d_ms,
        ..
    } = ev
    {
        if let Some(ttft) = ttft_ms {
            acc.ttfts.push(*ttft);
        }
        if let Some(dec) = d_ms {
            acc.decode_ms += *dec;
            acc.decode_samples += 1;
        }
        acc.model_ms += *total_ms;
    }
}

/// Assemble the trajectory view from the durable event stream.
///
/// The rows fold over the tail window only, so a long session costs the same to
/// draw as a short one. The session totals are a different question and are
/// answered by a pass over the whole log: the header reports what the session
/// spent, not what the visible page spent, and the status pane reads the same
/// whole-session figure.
pub(crate) fn build_view(
    events: &[SessionLogEntry],
    model: &str,
    max_turns: usize,
) -> TrajectoryView {
    let (window, first_turn) = tail_window(events, max_turns);
    let hidden_turns = first_turn.saturating_sub(1);
    let rows = build_rows(window, first_turn);
    // Session-level totals: read once from the whole log, never from the page.
    let mut acc = AccTotals::default();
    accumulate_session(events, &mut acc);
    build_summary(rows, &acc, model, hidden_turns)
}

/// Fold a slice of events into rows, numbering the first turn as first_turn.
///
/// A windowed read starts mid-session, so the number its oldest turn carries
/// comes from the caller rather than from the slice: numbering from the slice
/// would restart every page at the session's first turn.
pub(crate) fn build_rows(events: &[SessionLogEntry], first_turn: usize) -> Vec<TrajectoryRow> {
    fold_rows(events, first_turn, FoldMode::Summary).0
}

/// Fold a slice of events into rows, and each turn's records by key.
///
/// The mode decides what a record keeps: a paged read draws one line per turn
/// and keeps summaries, and a drill keeps the bodies it shows.
pub(crate) fn fold_rows(
    events: &[SessionLogEntry],
    first_turn: usize,
    mode: FoldMode,
) -> (
    Vec<TrajectoryRow>,
    Vec<(TrajectoryTurnKey, Vec<TrajectoryRecord>)>,
) {
    let mut accumulator = PageAccumulator::from_events(events, first_turn, mode);
    let rows = accumulator.finish();
    (rows, accumulator.into_records())
}

/// The rows one page's events accumulate to, and the state a later read
/// extends them with.
///
/// A page is accumulated once, when it lands. An append extends the page that
/// received it by applying the new events to this state, so the turns already
/// closed are never accumulated again: what an append costs is the events it
/// brought, not the page it lands in.
pub(crate) struct PageAccumulator {
    /// The turns already closed, in order.
    turns: Vec<TrajectoryTurn>,
    /// The turn still being appended to, if any.
    open: TurnBuilder,
    /// The number the next turn opened here carries.
    next_number: usize,
    pending_boundaries: Vec<TurnBoundary>,
    /// The model the page's first call used, so a switch across the page
    /// boundary is named.
    first_usage: Option<(String, u64)>,
    /// The model the page's last call used, and when it landed.
    last_usage: Option<(String, u64)>,
    /// The tool calls this page has seen. Carried rather than rebuilt: a
    /// result names a call the page read earlier.
    calls: CallIndex,
    spawned: HashSet<String>,
    /// Delegation calls a spawn has not claimed yet.
    unclaimed: Vec<String>,
    /// Each closed turn's records, for a fold that keeps them.
    records: Vec<(TrajectoryTurnKey, Vec<TrajectoryRecord>)>,
    /// Whether the previous event belonged to a compaction. Carried across
    /// batches so an append folds a gap the way a whole-page replay does.
    previous_was_compaction: bool,
}

/// Track whether the previous event belongs to a compaction, so two adjacent
/// compactions (split only by the summary the writer appends) merge. Any
/// other event breaks the adjacency.
fn next_compaction_adjacency(previous_was_compaction: bool, ev: &SessionLogEntry) -> bool {
    match &ev.event {
        SessionEvent::CompactionBoundary { .. } => true,
        SessionEvent::Summary { .. } => previous_was_compaction,
        _ => false,
    }
}

impl PageAccumulator {
    /// Accumulate a page's events into rows, numbering the first turn as
    /// first_turn.
    pub(crate) fn from_events(
        events: &[SessionLogEntry],
        first_turn: usize,
        mode: FoldMode,
    ) -> Self {
        Self::build(events, first_turn, TurnBuilder::new(mode))
    }

    /// Apply the events a read brought, extending what this page already holds.
    ///
    /// The batch is indexed before it is folded. A delegation's trigger call is
    /// drawn as the delegation rather than as a plain tool call, and only the
    /// spawn that answers it says so: indexing as the fold went would draw the
    /// call before the spawn that claims it had been seen.
    pub(crate) fn apply(&mut self, events: &[SessionLogEntry]) {
        for ev in events {
            note_call(&mut self.calls, ev);
            if let Some(claimed) = note_spawned(&mut self.spawned, &mut self.unclaimed, ev) {
                // The call the spawn answers may sit in an earlier batch, where
                // it was already folded: its record is dropped so the turn does
                // not draw the same work twice.
                self.open.drop_tool(&claimed);
            }
        }
        for ev in events {
            let boundary = apply_turn_boundary(
                &mut self.open,
                ev,
                &mut self.turns,
                &mut self.next_number,
                &mut self.pending_boundaries,
                &mut self.last_usage,
                &mut self.records,
                self.previous_was_compaction,
            );
            self.previous_was_compaction =
                next_compaction_adjacency(self.previous_was_compaction, ev);
            if boundary {
                continue;
            }
            // A page can start mid-run, where the first event is content: the
            // turn it belongs to is opened here, so it is numbered and it takes
            // that event's id as its identity.
            if !self.open.is_open() {
                self.next_number += 1;
                let boundaries = take(&mut self.pending_boundaries);
                self.open.open(ev, boundaries);
            }
            if self.first_usage.is_none()
                && let SessionEvent::TurnUsage {
                    model,
                    compaction: false,
                    ..
                } = &ev.event
                && !model.is_empty()
            {
                self.first_usage = Some((model.clone(), ev.ts));
            }
            apply_turn_content(&mut self.open, ev, &self.calls, &self.spawned);
        }
    }

    /// The model the page's first call used, and when it landed.
    pub(crate) fn first_usage(&self) -> Option<&(String, u64)> {
        self.first_usage.as_ref()
    }

    /// What the page leaves for whatever follows it.
    ///
    /// A boundary the log recorded between two turns, or the model the last
    /// call used, can sit at a page boundary: the page that follows needs both to
    /// name its first turn the way a fold over the two would.
    pub(crate) fn trailing(&self) -> (Vec<TurnBoundary>, Option<(String, u64)>) {
        (self.pending_boundaries.clone(), self.last_usage.clone())
    }

    /// The rows as they stand, with the open turn's own row last.
    pub(crate) fn rows(&self) -> Vec<TrajectoryRow> {
        let mut rows: Vec<TrajectoryRow> = self
            .turns
            .iter()
            .cloned()
            .map(TrajectoryRow::Turn)
            .collect();
        if let Some(turn) = self.open.snapshot(self.next_number) {
            rows.push(TrajectoryRow::Turn(turn));
        }
        rows
    }

    /// Close the open turn, for a fold nothing will append to.
    pub(crate) fn finish(&mut self) -> Vec<TrajectoryRow> {
        if let Some((turn, key, records)) = self.open.finalize(self.next_number) {
            self.turns.push(turn);
            self.records.push((key, records));
        }
        self.rows()
    }

    /// Drop the per-call input values the fold indexed but no longer needs,
    /// so a cached page does not hold every tool call's full JSON. The
    /// folded turns, their offsets, and the child-count baseline are kept.
    pub(crate) fn release_history(&mut self) {
        drop(take(&mut self.calls));
        drop(take(&mut self.spawned));
        drop(take(&mut self.unclaimed));
        drop(take(&mut self.records));
    }

    /// The records this fold kept, by key.
    pub(crate) fn into_records(self) -> Vec<(TrajectoryTurnKey, Vec<TrajectoryRecord>)> {
        self.records
    }
}

/// One turn's records, folded from the whole log: what a drill asks for, in a
/// test that reads a turn's records directly.
#[cfg(test)]
pub(crate) fn records_of(events: &[SessionLogEntry], turn: usize) -> Vec<TrajectoryRecord> {
    fold_rows(events, 1, FoldMode::Records)
        .1
        .into_iter()
        .nth(turn.saturating_sub(1))
        .map(|(_, records)| records)
        .unwrap_or_default()
}

/// Fold the whole log's token, failure, duration, and timing totals. This is
/// the session-level figure every surface reports; the windowed rows answer a
/// different question and must not feed it.
fn accumulate_session(events: &[SessionLogEntry], acc: &mut AccTotals) {
    let calls = index_calls(events);
    // The per-child return ledger, so only the growth since a child's prior
    // cumulative joins the tool totals rather than each cumulative.
    let mut child_count_baseline = ChildCountBaseline::default();
    for ev in events {
        process_event_timing(&ev.event, acc);
        match &ev.event {
            SessionEvent::TurnUsage {
                input_tokens,
                output_tokens,
                cache_read_input_tokens,
                model,
                input_reported,
                cache_read_reported,
                cache_write_reported,
                compaction,
                ..
            } => {
                // A compaction pass bills the session's account, so its
                // tokens land in the totals. It is not a turn's call: it
                // names no session model, counts no measured turn, and has
                // no decode time to divide its output by.
                if !*compaction && !model.is_empty() {
                    acc.models.insert(model.clone());
                }
                if session::is_unmeasured_recovery_usage(&ev.event) {
                    continue;
                }
                if !*compaction {
                    acc.decode_tokens += *output_tokens;
                    acc.usage_events += 1;
                }
                acc.total_in += *input_tokens;
                acc.total_out += *output_tokens;
                acc.cache_read += *cache_read_input_tokens;
                let provenance = UsageProvenance {
                    input_reported: *input_reported,
                    cache_read_reported: *cache_read_reported,
                    cache_write_reported: *cache_write_reported,
                };
                acc.usage_provenance = Some(match acc.usage_provenance {
                    Some(folded) => folded.merge(provenance),
                    None => provenance,
                });
            }
            SessionEvent::UserInput { .. } => acc.turns += 1,
            SessionEvent::ToolCall { .. } => acc.tool_calls += 1,
            SessionEvent::ToolResult {
                output,
                call_id,
                duration_ms,
                ..
            } => {
                if result_failed(output, call_id, &calls) {
                    acc.failures += 1;
                }
                acc.tool_ms += *duration_ms;
            }
            // The figures a return carries are the child's measured spend; a
            // return written without reading the child's log carries zeroes
            // nobody measured, and counting those would report a child that
            // ran no tools. The session header applies the same gate, so the
            // header and the turn rows count one log alike.
            SessionEvent::SubagentReturn {
                child_session_id,
                status,
                tool_calls,
                tool_failures,
                ledger_measured,
                ..
            } => {
                if *ledger_measured {
                    let (calls, failures) =
                        child_count_baseline.record(child_session_id, *tool_calls, *tool_failures);
                    acc.tool_calls += calls;
                    acc.failures += failures;
                }
                acc.failures += usize::from(delegation_failed(status));
            }
            _ => {}
        }
    }
    // Delegated usage comes from the one aggregator every surface shares, so
    // the trajectory totals and the status tally cannot drift apart.
    let delegated = aggregate_subagent_usage(events);
    acc.subagent = to_subagent_usage(delegated);
    // A recap runs between turns, so its spend is summed here rather than
    // through the turn counters, and the recap model stays out of the models
    // the session ran.
    let recap = session::aggregate_recap_spend(events);
    acc.recap = to_recap_spend(recap);
    // The session's own running time is the sum of what each turn took, which
    // is the same figure the turn rows report. The span between the log's
    // first and last event is a different question: it also covers the hours a
    // session sat idle between two turns, and reporting that as running time
    // overstates what the session spent.
    acc.duration_ms = active_turn_ms(events);
}

/// The sum of each turn's own span, from the event that opened it to the last
/// content event it carried. Between-turn records (context clear, compaction,
/// and a recap) do not extend the finished turn before them, so an overnight
/// gap followed by one of them never inflates the session total. A recap is
/// written during that gap, so counting it as content would stretch the turn
/// by the whole absence. None when the log carried no event to measure.
fn active_turn_ms(events: &[SessionLogEntry]) -> Option<u64> {
    let mut total = 0u64;
    let mut open: Option<(u64, u64, u64)> = None;
    for ev in events {
        match &ev.event {
            SessionEvent::UserInput { .. } => {
                if let Some((start, last, reported)) = open.take() {
                    total += last.saturating_sub(start).max(reported);
                }
                open = Some((ev.ts, ev.ts, 0));
            }
            SessionEvent::ContextCleared { .. }
            | SessionEvent::CompactionBoundary { .. }
            | SessionEvent::RecapAttempt { .. }
            | SessionEvent::AwayRecap { .. } => {}
            SessionEvent::RunCompleted { ms: Some(ms), .. } => {
                let entry = open.get_or_insert((ev.ts, ev.ts, 0));
                entry.2 = *ms;
            }
            _ => {
                let entry = open.get_or_insert((ev.ts, ev.ts, 0));
                entry.1 = entry.1.max(ev.ts);
            }
        }
    }
    if let Some((start, last, reported)) = open {
        total += last.saturating_sub(start).max(reported);
    }
    (!events.is_empty()).then_some(total)
}

/// The newest turns of a log, and the number the first of them carries.
///
/// A turn starts at a user input, so the window starts at the user input that
/// opens the oldest turn still shown. Anything before it belongs to an older
/// turn and is not read at all. max_turns of 0 means no limit.
///
/// A log that opens mid-run has model calls before its first user input, which
/// the fold treats as a turn of its own. That turn counts here too, or the
/// window would misnumber everything after it and under-report what it hid.
fn tail_window(events: &[SessionLogEntry], max_turns: usize) -> (&[SessionLogEntry], usize) {
    // A log that opens mid-run has model calls before its first user input,
    // which the fold treats as a turn of its own. It counts as a hidden turn
    // only when the window cuts it off, which it does whenever the window
    // starts at a user input.
    let leading_turn = usize::from(
        events
            .iter()
            .find(|e| !e.event.is_lineage_record())
            .is_some_and(|e| !matches!(e.event, SessionEvent::UserInput { .. })),
    );
    let starts: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.event, SessionEvent::UserInput { .. }))
        .map(|(i, _)| i)
        .collect();
    if max_turns == 0 || starts.len() <= max_turns {
        // Nothing is cut, so the window holds the session's first turn.
        return (events, 1);
    }
    let cut = starts[starts.len() - max_turns];
    let hidden = starts.len() - max_turns + leading_turn;
    (&events[cut..], hidden + 1)
}

/// A byte count as a compact string for the memory row.
pub(super) fn fmt_bytes(bytes: u32) -> String {
    if bytes >= 1024 {
        format!("{:.1}KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}
