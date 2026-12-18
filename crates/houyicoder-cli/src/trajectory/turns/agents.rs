//! The delegation records: a spawn opens one, the return closes it, and the
//! child's spend folds into the turn it belongs to.

use super::*;
use houyicoder_protocol::tool::delegation_failed;
use houyicoder_tui::view::trajectory_pane::EventUsage;

/// Child-side tool counts and span carried by a SubagentReturn event.
pub(super) struct ChildReturnStats {
    pub calls: u32,
    pub failures: u32,
    pub duration_ms: u64,
    pub ts: u64,
}

impl TurnBuilder {
    /// Open a delegation record, completed by the matching return.
    pub(super) fn begin_agent(
        &mut self,
        child_session_id: &str,
        subagent_type: &str,
        prompt_summary: &str,
        ts: u64,
    ) {
        self.touch(ts);
        let summary = if prompt_summary.is_empty() {
            format!("{subagent_type} delegated")
        } else {
            preview(prompt_summary)
        };
        let turn_number = {
            let seen = self
                .child_spawn_counts
                .entry(child_session_id.to_string())
                .or_insert(0);
            *seen += 1;
            *seen
        };
        let mut record = self.record(
            TrajectoryRecordKind::Agent,
            Some(subagent_type.to_string()),
            summary,
            ts,
        );
        record.child_delegation = Some(ChildDelegation {
            session_id: child_session_id.to_string(),
            turn_number,
        });
        let index = self.push(record);
        self.open_agents.insert(child_session_id.to_string(), index);
    }

    /// Close the delegation: its outcome, its summary, and what it spent.
    pub(super) fn finish_agent(
        &mut self,
        child_session_id: &str,
        status: &str,
        summary: &str,
        usage: Option<EventUsage>,
        child_provenance: UsageProvenance,
        stats: ChildReturnStats,
    ) {
        let ts = stats.ts;
        self.touch(ts);
        let index = match self.open_agents.remove(child_session_id) {
            Some(index) => index,
            // The spawn sits outside the loaded window: show the return on its
            // own record rather than dropping it silently.
            None => {
                let mut record = self.record(
                    TrajectoryRecordKind::Agent,
                    None,
                    format!("{child_session_id} returned"),
                    ts,
                );
                record.child_delegation = Some(ChildDelegation {
                    session_id: child_session_id.to_string(),
                    turn_number: 1,
                });
                self.push(record)
            }
        };
        let end_ms = self.offset(ts);
        self.note_span_end(index);
        let record = &mut self.records[index];
        if record.start_ms < end_ms {
            record.duration_ms = end_ms - record.start_ms;
            record.duration_measured = true;
        } else if record.duration_ms == 0 && stats.duration_ms > 0 {
            record.duration_ms = stats.duration_ms;
            record.duration_measured = true;
        }
        // The run itself is one call from the parent's side, so a run that
        // ended without its result is one failure on top of the child's own.
        let run_failed = delegation_failed(status);
        let failures = stats.failures as usize + usize::from(run_failed);
        match (stats.calls, failures) {
            (0, 0) => {}
            (calls, fails) => {
                // The turn list reads one call in the singular, so the agent row
                // that carries the same count does too.
                let unit = if calls == 1 { "call" } else { "calls" };
                record.summary = match fails {
                    0 => format!("{} ({calls} {unit})", record.summary),
                    _ => format!("{} ({calls} {unit} · {fails} failed)", record.summary),
                };
            }
        }
        record.failures = failures;
        self.tool_count = self.tool_count.saturating_add(stats.calls as usize);
        self.tool_fail = self.tool_fail.saturating_add(failures);
        // The mark states how the run ended; failures inside a run that
        // completed are counted and named in the summary, not drawn as a
        // failed run.
        record.outcome = match status {
            "" => RecordOutcome::Pending,
            _ if run_failed => RecordOutcome::Failed,
            _ => RecordOutcome::Ok,
        };
        // A child's usage also accumulates into the turn's own tokens, so the
        // turn row reports what this user request spent overall.
        if let Some(child_u) = usage {
            if let Some(tin) = child_u.input {
                self.tokens_in = Some(self.tokens_in.unwrap_or(0) + tin);
            }
            if let Some(tout) = child_u.output {
                self.tokens_out = Some(self.tokens_out.unwrap_or(0) + tout);
            }
            if let Some(cread) = child_u.cache_read {
                self.cache_read = Some(self.cache_read.unwrap_or(0) + cread);
            }
            if let Some(cwrite) = child_u.cache_write {
                self.cache_write = Some(self.cache_write.unwrap_or(0) + cwrite);
            }
        }
        // The turn's totals now hold the child's counts, so the child's
        // completeness governs them: a field it did not report cannot be read as
        // a measured zero in the turn's sum. This folds whether or not the child
        // recorded any count, so a child nobody measured leaves the turn's
        // account partial instead of reading as one that spent nothing.
        self.usage_provenance = self.usage_provenance.merge(child_provenance);
        record.usage = usage;
        if !summary.is_empty() && self.mode == FoldMode::Records {
            record.output = Some(summary.to_string());
        }
    }

    /// Close a delegation on its return: the record's outcome, the child's
    /// summary, and what the work spent.
    ///
    /// A return that recorded no tokens states no usage at all: it tells the
    /// parent nothing about the spend, which is not the same as a child that
    /// spent nothing. Its completeness still folds into the turn, so the turn
    /// and the session's own aggregation read alike rather than one claiming an
    /// account the other calls unknown.
    pub(super) fn apply_subagent_return(&mut self, ev: &SessionLogEntry) {
        let SessionEvent::SubagentReturn {
            child_session_id,
            status,
            summary,
            input_tokens,
            output_tokens,
            cache_read_input_tokens,
            cache_write_input_tokens,
            reasoning_tokens,
            input_reported,
            cache_read_reported,
            cache_write_reported,
            tool_calls,
            tool_failures,
            duration_ms,
            ledger_measured,
            ..
        } = &ev.event
        else {
            return;
        };
        let provenance = UsageProvenance {
            input_reported: *input_reported,
            cache_read_reported: *cache_read_reported,
            cache_write_reported: *cache_write_reported,
        };
        // A child counts as measured when any of its five counts is above zero,
        // the same bar the session's own aggregation holds it to: a child that
        // reported cache tokens without input or output still spent a real
        // amount, and dropping it would hide a recorded count.
        let measured = *input_tokens > 0
            || *output_tokens > 0
            || *cache_read_input_tokens > 0
            || *cache_write_input_tokens > 0
            || *reasoning_tokens > 0;
        // The tool counts a return carries are the child's cumulative totals,
        // so the growth since the last recorded for this child is what this
        // turn counts. The token fields are this leg's own spend and are taken
        // whole. An unmeasured return carries zeroes nobody measured, so its
        // counts neither count nor reset the ledger.
        let (delta_calls, delta_failures) = if *ledger_measured {
            self.child_count_baseline
                .record(child_session_id, *tool_calls, *tool_failures)
        } else {
            (0, 0)
        };
        let usage = measured.then_some(EventUsage {
            input: Some(*input_tokens),
            output: Some(*output_tokens),
            cache_read: Some(*cache_read_input_tokens),
            cache_write: Some(*cache_write_input_tokens),
            reasoning: Some(*reasoning_tokens),
            provenance,
        });
        let stats = if *ledger_measured {
            ChildReturnStats {
                calls: delta_calls as u32,
                failures: delta_failures as u32,
                duration_ms: *duration_ms,
                ts: ev.ts,
            }
        } else {
            ChildReturnStats {
                calls: 0,
                failures: 0,
                duration_ms: 0,
                ts: ev.ts,
            }
        };
        self.finish_agent(child_session_id, status, summary, usage, provenance, stats);
    }
}
