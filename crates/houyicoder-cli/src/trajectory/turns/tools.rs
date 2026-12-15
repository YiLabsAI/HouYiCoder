//! Tool-call records inside a user turn: a call opens a row, its result
//! completes it with the outcome the transcript chip states, and a
//! delegation's call is counted while its Agent record stands for the row.

use houyicoder_protocol::tool::{is_hook_refusal, tool_result_not_run, tool_result_refused};
use houyicoder_tui::result_body::extract_body;

use super::*;

impl TurnBuilder {
    /// Open a tool record. The matching result completes this same record, so
    /// one tool call is one row from call to result.
    pub(super) fn begin_tool(
        &mut self,
        call_id: &str,
        tool: &str,
        input: &serde_json::Value,
        ts: u64,
    ) {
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

    pub(super) fn finish_tool(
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
        // The open call carries the tool name; a result whose call sits
        // outside the loaded window has none and takes the generic body.
        let open = self.open_tools.remove(call_id);
        let tool = open
            .and_then(|i| self.records[i].name.as_deref())
            .unwrap_or_default();
        let body = extract_body(tool, &output.to_string());
        let index = match open {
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
        let blocked_by = self.pending_block.take();
        // A call the runner answered without running it neither failed nor
        // succeeded; the words follow the transcript's chip for the same call.
        record.outcome = if failed {
            RecordOutcome::Failed
        } else if is_hook_refusal(output) {
            RecordOutcome::Blocked
        } else if tool_result_refused(output) {
            RecordOutcome::Refused
        } else if tool_result_not_run(output) {
            RecordOutcome::Stopped
        } else {
            RecordOutcome::Ok
        };
        if failed {
            self.tool_fail += 1;
            record.failures = 1;
        }
        if record.outcome == RecordOutcome::Blocked
            && let (Some(hook), Some(output)) = (blocked_by, record.output.as_mut())
        {
            *output = format!("blocked by {hook}\n\n{output}");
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
        self.note_span_end(index);
    }

    /// Drop the record a delegation's trigger call opened.
    /// Count a delegation's tool call, whose row is its Agent record.
    pub(super) fn count_delegation_call(&mut self, ts: u64) {
        self.touch(ts);
        self.tool_count += 1;
    }

    pub(in crate::trajectory) fn drop_tool(&mut self, call_id: &str) -> bool {
        let Some(index) = self.open_tools.remove(call_id) else {
            return false;
        };
        self.records.remove(index);
        if !self.record_spans.is_empty() {
            self.record_spans.remove(index);
        }
        // The delegation's Agent record stands for this call, so the call
        // stays counted: the session header counts every call the model made.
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
}
