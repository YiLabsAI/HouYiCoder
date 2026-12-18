//! Cumulative session usage and current context occupancy.

use std::sync::{Arc, Mutex};

use houyicoder_context::{SessionEvent, SessionLogEntry};
use houyicoder_protocol::frontend::status::OccupancySource;
use houyicoder_protocol::llm::{Usage, UsageProvenance};

use super::occupancy::OccupancyState;
use crate::agent::turn::outcome_counts::ToolOutcomeCounts;
use houyicoder_api::session::{is_compaction_usage, recorded_turn_usage};

/// Cumulative token usage across turns, shared between the drive loop (writer)
/// and a status snapshot (reader) via an Arc<Mutex>. Tracks the running sum,
/// the last response's input_tokens, and the current session occupancy.
#[derive(Debug)]
pub struct UsageAccumulator {
    cumulative: Usage,
    last_input_tokens: u32,
    occupancy: Option<OccupancyState>,
    /// Total tool calls the model asked for this session: executions,
    /// refusals, and calls answered without running. Counted in
    /// resolve_turn after each batch; presented in /context so the user sees
    /// how chatty the agent is.
    tool_calls: u32,
    /// Tool executions that returned a value (not an {"error": ..} payload).
    tool_success: u32,
    /// Tool executions that errored (the drive loop wraps ToolError into an
    /// {"error": ..} payload so the model sees it; counted here for /context).
    tool_errors: u32,
    /// Tool calls refused before they ran, by the user or a hook.
    tool_refused: u32,
}

impl UsageAccumulator {
    /// Fold one response's usage into the cumulative tally and remember its
    /// input plus output as the measured occupancy. Called by the drive loop
    /// after each model call.
    pub fn record(&mut self, turn: &Usage) {
        self.add_cumulative(turn);
        self.last_input_tokens = turn.input_tokens;
        if turn.provenance.input_reported && turn.input_tokens > 0 {
            self.occupancy = Some(OccupancyState {
                tokens: turn.input_tokens.saturating_add(turn.output_tokens),
                source: OccupancySource::Measured,
            });
        }
    }

    /// Fold a compaction pass's provider spend into the cumulative tally
    /// without disturbing the main session's occupancy or last input.
    pub(crate) fn record_compaction(&mut self, turn: &Usage) {
        self.add_cumulative(turn);
    }

    fn add_cumulative(&mut self, turn: &Usage) {
        self.cumulative.input_tokens += turn.input_tokens;
        self.cumulative.output_tokens += turn.output_tokens;
        self.cumulative.total_tokens += turn.total_tokens;
        self.cumulative.non_cached_input_tokens += turn.non_cached_input_tokens;
        self.cumulative.cache_read_input_tokens += turn.cache_read_input_tokens;
        self.cumulative.cache_write_input_tokens += turn.cache_write_input_tokens;
        self.cumulative.reasoning_tokens += turn.reasoning_tokens;
        // The cumulative account is complete only when every folded turn was:
        // an unreported part hides inside a total that otherwise reads as
        // reported. The all-reported seed makes the first turn decide.
        self.cumulative.provenance = self.cumulative.provenance.merge(turn.provenance);
    }

    /// Continue the tally from the turns a session's log already holds, so a
    /// runner that reopened the session reports that session's totals rather
    /// than only the turns since it reopened. The cumulative figures, the last
    /// reported input, and the occupancy seed are restored from the log.
    ///
    /// The tool counters are not seeded. The log's result payloads are
    /// classified by the session reader's rule and the live loop's by the
    /// observability layer's, so a seeded count would answer the same
    /// question with a second rule and drift from the live one. They stay
    /// per-run; the usage figures above are per-session.
    pub fn seed_from_events(&mut self, events: &[SessionLogEntry], static_overhead: u32) {
        for entry in events {
            if let SessionEvent::CompactionBoundary { post_tokens, .. } = &entry.event {
                let tokens = post_tokens
                    .saturating_add(u64::from(static_overhead))
                    .min(u64::from(u32::MAX)) as u32;
                self.occupancy = Some(OccupancyState {
                    tokens,
                    source: OccupancySource::Estimated,
                });
                continue;
            }
            let Some((_, turn)) = recorded_turn_usage(&entry.event) else {
                continue;
            };
            self.cumulative = self.cumulative.saturating_add(&turn);
            if !is_compaction_usage(&entry.event) {
                self.last_input_tokens = turn.input_tokens;
                if turn.provenance.input_reported && turn.input_tokens > 0 {
                    self.occupancy = Some(OccupancyState {
                        tokens: turn.input_tokens.saturating_add(turn.output_tokens),
                        source: OccupancySource::Measured,
                    });
                }
            }
        }
    }

    /// Fold one tool execution's outcome into the session tally. ok = the
    /// tool returned a value (not an {"error": ..} payload). Called by
    /// resolve_turn after each tool runs.
    pub fn record_tool(&mut self, ok: bool) {
        self.tool_calls += 1;
        if ok {
            self.tool_success += 1;
        } else {
            self.tool_errors += 1;
        }
    }

    /// Fold a batch of tool outcomes into the session tally at once. Used by
    /// resolve_turn which counts the outcomes across a partition batch then
    /// records under a single lock (the loop holds an await, so the lock
    /// cannot span it). The named counts travel together so a field cannot
    /// be handed to the wrong slot.
    pub(crate) fn record_tool_batch(&mut self, counts: &ToolOutcomeCounts) {
        self.tool_calls += counts.calls;
        self.tool_success += counts.ok;
        self.tool_errors += counts.err;
        self.tool_refused += counts.refused;
    }

    /// The cumulative tool tallies, read as one value so a snapshot cannot
    /// mix figures from two different lock scopes.
    pub(crate) fn tool_counts(&self) -> ToolOutcomeCounts {
        ToolOutcomeCounts {
            calls: self.tool_calls,
            ok: self.tool_success,
            err: self.tool_errors,
            refused: self.tool_refused,
        }
    }

    /// The cumulative tally across all recorded turns.
    pub fn cumulative(&self) -> Usage {
        self.cumulative.clone()
    }

    /// The last response's input_tokens: the provider's own count for the last
    /// call. This is the billing fact, while occupancy is that input plus the
    /// output, or the assembled estimate when no report is current. The
    /// observability log's context_pct tracks this provider count per turn, so
    /// the two legitimately differ and neither should be made to follow the
    /// other.
    pub fn last_input_tokens(&self) -> u32 {
        self.last_input_tokens
    }

    /// Total tool executions this session.
    pub fn tool_calls(&self) -> u32 {
        self.tool_calls
    }

    /// Tool executions that returned a value (not an error payload).
    pub fn tool_success(&self) -> u32 {
        self.tool_success
    }

    /// Tool executions that errored.
    pub fn tool_errors(&self) -> u32 {
        self.tool_errors
    }

    /// Tool calls refused before they ran, by the user or a hook.
    pub fn tool_refused(&self) -> u32 {
        self.tool_refused
    }

    /// The current occupancy figure and its source, when one exists.
    pub(crate) fn occupancy(&self) -> Option<OccupancyState> {
        self.occupancy
    }

    /// Replace the current occupancy figure.
    pub(crate) fn set_occupancy(&mut self, occupancy: Option<OccupancyState>) {
        self.occupancy = occupancy;
    }

    /// Reset the tally (a new session / clear). The host calls this when the
    /// user starts a fresh session so the cumulative figure reflects only the
    /// current session, not the runner's whole lifetime.
    pub fn reset(&mut self) {
        *self = UsageAccumulator::default();
    }
}

impl Default for UsageAccumulator {
    fn default() -> Self {
        Self {
            // Seed the provenance fold with the AND identity: a sum of zero
            // measured turns is complete, so the first recorded turn decides
            // whether the tally stays reported or turns unreported.
            cumulative: Usage {
                provenance: UsageProvenance::ALL_REPORTED,
                ..Usage::default()
            },
            last_input_tokens: 0,
            occupancy: None,
            tool_calls: 0,
            tool_success: 0,
            tool_errors: 0,
            tool_refused: 0,
        }
    }
}

/// A shared accumulator the runner hands to spawned run tasks (writer) and
/// reads from status_snapshot (reader).
pub(crate) type SharedUsage = Arc<Mutex<UsageAccumulator>>;
