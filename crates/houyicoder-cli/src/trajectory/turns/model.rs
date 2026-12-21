//! Model-call record accumulation inside a user turn: thinking, text,
//! timing spans, usage totals, and per-call model-switch tracking.

use houyicoder_api::session::is_unmeasured_recovery_usage;
use houyicoder_context::SessionEvent;
use houyicoder_protocol::llm::UsageProvenance;
use houyicoder_tui::view::trajectory_pane::{EventTiming, EventUsage, RecordOutcome};

use super::super::view::preview;
use super::{FoldMode, TurnBuilder};

impl TurnBuilder {
    /// Fold the assistant's reply and thinking into the open model call.
    pub(super) fn attach_assistant(&mut self, text: &str, thinking: &Option<String>, ts: u64) {
        self.touch(ts);
        let index = self.current_model_index(ts);
        self.note_span_end(index);
        if !text.is_empty() {
            self.model_tool_row = false;
        }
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
                self.model_tool_row = false;
            }
        }
    }

    /// Fold a streamed reasoning chunk into the open model call.
    pub(super) fn attach_reasoning(&mut self, text: &str, ts: u64) {
        self.touch(ts);
        let index = self.current_model_index(ts);
        self.note_span_end(index);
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
            self.model_tool_row = false;
        }
    }

    pub(super) fn attach_timing(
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
        self.note_span_end(index);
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
        if !self.records[index].duration_measured {
            self.records[index].duration_ms = total_ms;
            self.records[index].duration_measured = true;
        }
    }

    /// Sum one model call's usage into the turn and onto the call's own record.
    pub(super) fn apply_usage(&mut self, ev: &SessionEvent, ts: u64) {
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
        if !*compaction && !*recovery {
            self.prev_call_input = self.last_call_input;
            self.last_call_input = (*input_reported).then_some(*input_tokens);
            self.last_call_cache_read = (*cache_read_reported).then_some(*cache_read_input_tokens);
        }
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
            if *reasoning_tokens > 0 {
                self.reasoning_tokens =
                    Some(self.reasoning_tokens.unwrap_or(0) + *reasoning_tokens);
            }
            self.usage_provenance = self.usage_provenance.merge(call_provenance);
        }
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
        self.note_span_end(index);
        let record = &mut self.records[index];
        if record.name.is_none() && !ev_model.is_empty() {
            record.name = Some(ev_model.clone());
            if let Some(prior) = prior_model.filter(|prior| prior != ev_model) {
                record.model_switch_from = Some(prior);
            }
        }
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
}
