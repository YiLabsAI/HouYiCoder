//! Session-log append helpers for Runner. Each Runner method here writes a
//! specific event kind to the lossless event log; new_event stamps a fresh id +
//! wall clock before the store sets prev_hash on append.

pub(crate) mod reducer;

pub(crate) mod cache_break;
mod cache_decisions;
mod cas_events;
use cache_break::now_millis;
mod fold;
mod hook;
mod input;
mod large_output;
pub(crate) use large_output::ISOLATE_LARGE_OUTPUT_BYTES;
mod prompt_recorder;
mod prompt_writes;
pub(crate) use prompt_recorder::PromptRecorder;
mod tool_diff;
pub(crate) use prompt_writes::PendingPromptWrites;
pub(crate) use tool_diff::split_tool_diff;
pub(crate) mod timing;
pub(crate) use hook::{emit_user_notice, record_hook_signals};

use std::time::{SystemTime, UNIX_EPOCH};

use crate::agent::memory::failure_recall::FailureSignal;
use crate::agent::multi_agent::spawn::completion_notice_pending;
use crate::agent::turn::result::run_completion_status;
use crate::observability::evolution::REDUNDANCY_INPUT_PREVIEW_CAP;
use crate::observability::truncate_str;
use houyicoder_api::agent_event::{AgentEventHandlers, RunCompletionStatus, RunLifecycleEvent};
use houyicoder_context::{
    CompactionOrigin, EventId, NotificationTopic, PromptFingerprintFields, SessionEvent, SessionId,
    SessionLogEntry, ToolDiff,
};
use houyicoder_protocol::llm::{OutputItem, Usage};
use houyicoder_protocol::tool::is_user_shell_call_id;
use serde_json::Value;

use super::compaction::CompactionOutcome;
use super::hook::CompactTrigger;
use super::hook::{HookEvent, codec::HookOutcome};
use super::manifest::SummarizerSpend;
use super::{CompletionResponse, RunError, RunOutcome, RunResult, Runner};
use std::env::var;

/// Emit progress after a completed turn when the run will continue.
pub(crate) fn emit_turn_progress(
    events: &AgentEventHandlers,
    response: &CompletionResponse,
    turn: u32,
    usage: &Usage,
) {
    let tool_uses = response
        .output
        .iter()
        .filter(|item| matches!(item, OutputItem::ToolCall { .. }))
        .count() as u32;
    let last_activity = response.output.iter().rev().find_map(|item| match item {
        OutputItem::ToolCall { name, .. } => Some(name.clone()),
        _ => None,
    });
    events.emit_run_lifecycle(RunLifecycleEvent::TurnCompleted {
        turn,
        cumulative_tokens: usage.input_tokens as u64 + usage.output_tokens as u64,
        tool_uses,
        last_activity,
    });
}

/// How long a tool call ran and when it started, carried to the durable
/// result record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ToolTiming {
    pub(crate) duration_ms: u64,
    pub(crate) started_at_ms: Option<u64>,
}

impl Runner {
    /// Emit a user-visible notice for actionable runtime conditions.
    pub(crate) fn emit_system_line(&self, text: String) {
        emit_user_notice(&self.events, text);
    }

    /// Emit the lifecycle event represented by a run result. An approval
    /// Interruption is a pause rather than a completed run, so it emits
    /// nothing; resume reports the eventual completion or failure.
    pub(crate) fn emit_run_result(&self, result: &Result<RunResult, RunError>) {
        let (status, summary) = match result {
            Ok(run) => {
                if matches!(run.outcome, RunOutcome::Interruption(_)) {
                    return;
                }
                let (mut status, summary) = run.outcome.terminal_status();
                if self.turn_limit_wrapped() && matches!(run.outcome, RunOutcome::FinalOutput(_)) {
                    status = RunCompletionStatus::TurnLimitReached;
                }
                (status, summary)
            }
            Err(error) => (run_completion_status(result), error.to_string()),
        };
        self.events
            .emit_run_lifecycle(RunLifecycleEvent::Completed { status, summary });
    }
    /// Surface the one overflow case the catalog cannot self-heal, when the
    /// provider rejected an over-long request but its error body carried no
    /// parseable limit and the request had no measurable input, so no window
    /// could be learned. The notice points the user at the catalog override
    /// rather than guessing.
    /// Dedup-per-(model,session) is a follow-up; the case is rare.
    pub(crate) fn emit_unactionable_overflow(&self, model: &str) {
        self.emit_system_line(format!(
            "{model} was rejected as too long but the provider did not report its limit; set model.catalog[{model}].context_window to this model's real window",
        ));
    }

    /// Append a background notification: a subagent finished or a command
    /// reached a terminal state, and the model must learn of it at this turn
    /// boundary. Distinct from append_mid_turn_input (a user interjection) so
    /// the durable log + the assembly distinguish a background result from a
    /// user message. The topic decides how the assembly frames it. turn +
    /// order are best-effort (the event-log order is authoritative, as with
    /// SubagentReturn).
    ///
    /// A child completion is appended under the log lock and only when the log
    /// still owes the model that notice: the reconciliation pass can announce
    /// the same ending while the completion sits in the in-memory queue, and
    /// the model reads one report per ending.
    pub(crate) async fn append_notification(
        &self,
        session: SessionId,
        source_id: String,
        topic: NotificationTopic,
        text: String,
        capture: Option<Value>,
    ) -> Result<(), RunError> {
        let event = new_event(
            session,
            SessionEvent::NotificationInjected {
                child_session_id: source_id.clone(),
                turn: 0,
                order: 0,
                topic: topic.as_word().to_string(),
                summary: text,
                capture,
            },
        );
        match topic {
            NotificationTopic::ChildCompletion => {
                let word = topic.as_word().to_string();
                let owed = move |log: &[SessionLogEntry]| {
                    completion_notice_pending(log, &source_id, &word)
                };
                self.store.append_if(event, &owed).await?;
            }
            NotificationTopic::Task => {
                self.store.append(event).await?;
            }
        }
        Ok(())
    }

    /// Observe a batch of to-be-executed calls for redundancy, then append a
    /// dedup reminder for each newly-flagged duplicate as a persisted MetaUser
    /// event so the next turn's assembly hands it to the model as a
    /// system-reminder. This is the instant-feedback half of the reward loop
    /// (the delayed half is the dream distilling lessons from the same
    /// signal). Best-effort: a failed append logs and never fails the run
    /// (redundancy is an observer, not a gate). prev_records is the records
    /// length before check_batch so only the newly-flagged calls this batch
    /// get a reminder.
    pub(crate) async fn observe_redundancy(
        &self,
        session: SessionId,
        calls: &[(&str, &serde_json::Value)],
    ) {
        if var("HOUYICODER_REWARD_OFF").is_ok() {
            return;
        }
        let (prev_flagged, prev_retry, prev_retry_tools) = {
            let t = self.redundancy.lock().expect("redundancy");
            (
                t.flagged_total(),
                t.retry_after_error(),
                t.retry_tools().len(),
            )
        };
        if let Ok(mut t) = self.redundancy.lock() {
            t.check_batch(calls.iter().copied());
        }
        let (new_redundant, new_retry, tools, retry_tools, retry_inputs) = {
            let t = self.redundancy.lock().expect("redundancy");
            let nr = (t.flagged_total() - prev_flagged) as u32;
            let nretry = t.retry_after_error() - prev_retry;
            // The ring is capped at 256; once full, skip(prev_records) is
            // always skip(256) = empty. Use the ring tail (the most recent
            // nr items) instead, which is correct regardless of cap state.
            let rec_len = t.records().len();
            let take = (nr as usize).min(rec_len);
            let start = rec_len.saturating_sub(take);
            let tools: Vec<String> = t
                .records()
                .iter()
                .skip(start)
                .map(|r| r.tool.clone())
                .collect();
            let redundant_inputs: Vec<String> = t
                .records()
                .iter()
                .skip(start)
                .map(|r| r.input_preview.clone())
                .collect();
            let retry_tools: Vec<String> = t
                .retry_tools()
                .iter()
                .skip(prev_retry_tools)
                .cloned()
                .collect();
            (nr, nretry, tools, retry_tools, redundant_inputs)
        };
        self.recall_repeated_calls(
            session,
            calls,
            &retry_tools,
            &retry_inputs,
            new_retry,
            new_redundant,
        )
        .await;
        // Durable reward observation: a later dream can scan cross-session
        // reward trends from the trajectory log (the in-memory tracker is
        // process-scoped and lost on exit). Only appended when this batch
        // flagged something, so a quiet turn writes nothing.
        if (new_redundant > 0 || new_retry > 0)
            && let Err(e) = self
                .store
                .append(new_event(
                    session,
                    SessionEvent::RewardObservation {
                        redundant: new_redundant,
                        retry_after_error: new_retry,
                    },
                ))
                .await
        {
            tracing::warn!("reward observation append failed: {e}");
        }
        for tool in &tools {
            let text = format!(
                "Note: you just called {tool} with the same input earlier; the prior result is still valid. Reuse it instead of calling again — re-issuing the same call wastes tokens without new information."
            );
            if let Err(e) = self
                .store
                .append(new_event(session, SessionEvent::MetaUser { text }))
                .await
            {
                tracing::warn!("redundancy reminder append failed: {e}");
            }
        }
        // Blind-retry warning: the agent re-issued a call that already failed
        // with the same input, without changing anything. Unlike the redundant-
        // call reminder (the prior result is still valid), the prior result
        // was an error — re-running it will likely produce the same error.
        // This real-time nudge lets the agent course-correct within the
        // current query, not just in the next query after the dream writes a
        // lesson.
        for tool in &retry_tools {
            let text = format!(
                "Note: you just re-issued {tool} with the same input that already failed, without \
                 changing anything between attempts. This is a blind retry — the result will \
                 likely be the same error. Diagnose the prior error output and change your \
                 approach before retrying."
            );
            if let Err(e) = self
                .store
                .append(new_event(session, SessionEvent::MetaUser { text }))
                .await
            {
                tracing::warn!("blind-retry reminder append failed: {e}");
            }
        }
    }

    /// Recall lessons when a repeat call or blind retry is detected.
    async fn recall_repeated_calls(
        &self,
        session: SessionId,
        calls: &[(&str, &serde_json::Value)],
        retry_tools: &[String],
        retry_inputs: &[String],
        new_retry: u32,
        new_redundant: u32,
    ) {
        if new_retry == 0 && new_redundant == 0 {
            return;
        }
        let signals: Vec<FailureSignal> = calls
            .iter()
            .filter(|(tool, input)| {
                let preview = truncate_str(&input.to_string(), REDUNDANCY_INPUT_PREVIEW_CAP);
                retry_tools.iter().any(|r| r == tool) || retry_inputs.iter().any(|r| r == &preview)
            })
            .map(|(tool, input)| FailureSignal {
                tool: (*tool).to_string(),
                input: (*input).clone(),
                output: Value::Null,
            })
            .collect();
        if !signals.is_empty()
            && let Err(error) = self.memory.recall_after_failures(session, &signals).await
        {
            tracing::warn!("failure recall after repeat call failed: {error}");
        }
    }

    /// Append one turn's model response: Reasoning events, then a single
    /// AssistantMessage (concatenated text — anchors the tool calls), then the
    /// ToolCall events. The assembly groups AssistantMessage + its ToolCalls.
    ///
    /// The accumulated reasoning text is attached to the AssistantMessage as
    /// the thinking field so the assembled input has a single-source view of
    /// the reasoning that preceded the message. The raw Reasoning events also
    /// land in the log for replay fidelity.
    ///
    /// fidelity limitation: all Text items are concatenated into one
    /// AssistantMessage and all ToolCalls follow it, so the model's emit order
    /// of interleaved Text/ToolCall blocks is not preserved. InputItem's
    /// Assistant { content: String, tool_calls: Vec } can't represent
    /// interleaving either. Most providers accept the flattened wire form and
    /// the model rarely interleaves meaningfully, so this is a documented
    /// gap — the fix is to widen Assistant to an ordered block list when a real
    /// provider needs it.
    pub(crate) async fn append_response_events(
        &self,
        session: SessionId,
        response: &CompletionResponse,
    ) -> Result<(), RunError> {
        let mut thinking_text = String::new();
        for item in &response.output {
            if let OutputItem::Reasoning { text } = item {
                self.store
                    .append(new_event(
                        session,
                        SessionEvent::Reasoning { text: text.clone() },
                    ))
                    .await?;
                thinking_text.push_str(text);
            }
        }
        let mut assistant_text = String::new();
        for item in &response.output {
            if let OutputItem::Text { text } = item {
                assistant_text.push_str(text);
            }
        }
        let thinking = if thinking_text.is_empty() {
            None
        } else {
            Some(thinking_text)
        };
        self.store
            .append(new_event(
                session,
                SessionEvent::AssistantMessage {
                    text: assistant_text,
                    thinking,
                },
            ))
            .await?;
        for item in &response.output {
            if let OutputItem::ToolCall { id, name, input } = item {
                self.store
                    .append(new_event(
                        session,
                        SessionEvent::ToolCall {
                            call_id: id.clone(),
                            tool: name.clone(),
                            input: input.clone(),
                        },
                    ))
                    .await?;
            }
        }
        Ok(())
    }

    /// Append a tool-result event for the given call id. duration_ms is the
    /// wall-clock length of the tool call this result answers (0 when the
    /// host did not time it — fallback, interrupted, and blocked results carry
    /// 0 since no real execution ran).
    ///
    /// isolate stage (PostToolUse): when the serialized output exceeds
    /// ISOLATE_LARGE_OUTPUT_BYTES, externalize it to the CAS (block_put) and
    /// append a block_ref marker carrying an inline preview instead of the
    /// raw content. The raw stays in the CAS for on-demand materialize; the
    /// assembled context carries a small pointer. Fail-closed: on no backend or
    /// block_put failure, append the raw output (no content loss).
    /// Append a tool-call event the runner raises itself rather
    /// than carried by a model response (the entitlement ask raised after
    /// a failed command). Pending-approval scans read it, and the model
    /// sees a coherent ToolCall + ToolResult pair in the transcript.
    pub(crate) async fn append_tool_call(
        &self,
        session: SessionId,
        call_id: &str,
        tool: &str,
        input: serde_json::Value,
    ) -> Result<(), RunError> {
        self.store
            .append(new_event(
                session,
                SessionEvent::ToolCall {
                    call_id: call_id.to_string(),
                    tool: tool.to_string(),
                    input,
                },
            ))
            .await?;
        Ok(())
    }

    pub(crate) async fn append_tool_result(
        &self,
        session: SessionId,
        call_id: String,
        tool: &str,
        output: serde_json::Value,
        duration_ms: u64,
    ) -> Result<(), RunError> {
        let (output, diff) = split_tool_diff(output);
        let timing = ToolTiming {
            duration_ms,
            started_at_ms: None,
        };
        self.append_tool_result_parts(session, call_id, tool, output, diff, timing)
            .await
    }

    /// Store a finished call whose diff is already lifted out of the body by
    /// split_tool_diff. The dispatch chokepoint owns the split, so the hooks,
    /// the redundancy observer, and the outcome telemetry run on the stripped
    /// and bounded body rather than the raw full-file text, and the diff is
    /// carried to storage without a second parse.
    pub(crate) async fn append_tool_result_parts(
        &self,
        session: SessionId,
        call_id: String,
        tool: &str,
        output: serde_json::Value,
        diff: Option<ToolDiff>,
        timing: ToolTiming,
    ) -> Result<(), RunError> {
        // A command the user typed at the direct shell prompt is already
        // bounded by the bash tool (a newline-aligned head and tail) and is
        // meant to expand inline in the transcript. Externalizing it here
        // would replace the bounded body with a 200-char preview the user
        // cannot read without a retrieval, so the isolate step is skipped for
        // those calls. The exec-time capture still holds the full output.
        let output = if is_user_shell_call_id(&call_id) {
            output
        } else {
            self.isolate_large_output(tool, output).await
        };
        self.store
            .append(new_event(
                session,
                SessionEvent::ToolResult {
                    call_id,
                    output,
                    duration_ms: timing.duration_ms,
                    started_at_ms: timing.started_at_ms,
                    diff,
                },
            ))
            .await?;
        Ok(())
    }

    /// Drive a manual compaction of the session: replay the event log, fire
    /// PreCompact hooks (whose Inject output becomes custom summarization
    /// instructions), build + commit a CheckpointManifest, then fire
    /// PostCompact. The /compact command calls this. Returns the outcome
    /// (folded count, manifest id, pre/post token estimates) for the wire
    /// reply. The assembled context picks up the manifest on the next turn's
    /// build_for_turn — compaction does not reduce the in-flight context
    /// immediately, only the next turn's window.
    pub async fn compact(&self, session: SessionId) -> Result<CompactionOutcome, RunError> {
        self.run_compaction(
            session,
            CompactTrigger::Manual,
            CompactionOrigin::Manual,
            None,
        )
        .await
    }

    /// Append a logical turn boundary. The durable companion to the in-memory
    /// start_turn: every model-call entry appends one, so a turn that never
    /// reaches a TurnUsage (cancelled / errored mid-stream) still carries a
    /// boundary marker. The trajectory view groups turns on this, not on
    /// UserInput (a single prompt spans N tool-iteration turns); assembling
    /// model input skips the marker.
    pub(crate) async fn append_turn_started(&self, session: SessionId) -> Result<(), RunError> {
        let (turn, call_in_turn) = match self.observability.lock() {
            Ok(ol) => ol.turn_coords(),
            Err(_) => (0, 0),
        };
        self.store
            .append(new_event(
                session,
                SessionEvent::TurnStarted { turn, call_in_turn },
            ))
            .await?;
        Ok(())
    }

    /// Append a per-turn abort marker: the viewed-child Esc cancelled the
    /// turn's model call without killing the run. The marker is a durable
    /// boundary so the transcript shows the interrupt + the next turn starts
    /// fresh. Skipped from model input (a TurnAborted is a boundary, not
    /// content), so the model does not see the marker on the next call.
    pub(crate) async fn append_turn_interrupted(&self, session: SessionId) -> Result<(), RunError> {
        self.store
            .append(new_event(
                session,
                SessionEvent::TurnAborted {
                    reason: "interrupted by user".into(),
                },
            ))
            .await?;
        Ok(())
    }

    /// Append the per-turn usage event: the durable cost record the
    /// trajectory's cost + cache dimensions read on resume, export, and the
    /// self-evolution re-reads. Inline primitive fields (not the provider
    /// Usage type) keep the context crate a serde-only leaf; the mapping
    /// happens here at the append boundary. turn + call_in_turn are read from
    /// the in-memory OL (set by start_turn / record_turn) so the durable
    /// stream carries its own logical-turn grouping — /trajectory renders
    /// a turn with its retry count by grouping on turn instead of deriving boundaries from the
    /// event order. recovery marks a length-recovery continuation so per-call
    /// retry cost is queryable without correlating against TruncationVerdict.
    pub(crate) async fn append_turn_usage(
        &self,
        session: SessionId,
        model: &str,
        usage: &Usage,
        recovery: bool,
        effort: Option<&str>,
    ) -> Result<(), RunError> {
        let (turn, call_in_turn) = match self.observability.lock() {
            Ok(ol) => ol.turn_coords(),
            Err(_) => (0, 0),
        };
        let fingerprint = self.context_builder.prompt_hash();
        self.store
            .append(new_event(
                session,
                SessionEvent::TurnUsage {
                    turn,
                    call_in_turn,
                    input_tokens: usage.input_tokens as u64,
                    output_tokens: usage.output_tokens as u64,
                    cache_read_input_tokens: usage.cache_read_input_tokens as u64,
                    cache_write_input_tokens: usage.cache_write_input_tokens as u64,
                    reasoning_tokens: usage.reasoning_tokens as u64,
                    model: model.to_string(),
                    recovery,
                    effort: effort.map(str::to_string),
                    input_reported: usage.provenance.input_reported,
                    cache_read_reported: usage.provenance.cache_read_reported,
                    cache_write_reported: usage.provenance.cache_write_reported,
                    cas_recorded: true,
                    compaction: false,
                },
            ))
            .await?;
        if let Some(fingerprint) = fingerprint {
            self.store
                .append(new_event(
                    session,
                    SessionEvent::PromptFingerprint(PromptFingerprintFields {
                        system: fingerprint.system,
                        sections: fingerprint.sections.to_array(),
                        tools: fingerprint.tools,
                    }),
                ))
                .await?;
        }
        // Cache-break detection compares cache_read against the expected shared
        // prefix min(prev_input, current_input) and records the cause with the
        // figures it measured.
        self.append_cache_break(session, usage).await?;
        self.append_cache_decisions(session, model).await?;
        self.append_cas_views(session).await?;
        // Remember the prefix this response was served against, so the next
        // break can tell which half of it moved.
        if let Ok(mut slot) = self.cache_prev_prefix.lock() {
            *slot = self
                .context_builder
                .prompt_hash()
                .map(|fp| (fp, now_millis()));
        }
        Ok(())
    }

    /// Append the provider spend of a compaction pass. The record is a
    /// TurnUsage with the compaction marker, so the session account counts it
    /// while per-turn figures and cache-liveness detection stay untouched: the
    /// pass is not a call inside a turn and must not advance the turn's cache
    /// baseline.
    pub(crate) async fn append_compaction_usage(
        &self,
        session: SessionId,
        spend: &SummarizerSpend,
    ) -> Result<(), RunError> {
        let (turn, call_in_turn) = match self.observability.lock() {
            Ok(ol) => ol.turn_coords(),
            Err(_) => (0, 0),
        };
        let usage = &spend.usage;
        self.store
            .append(new_event(
                session,
                SessionEvent::TurnUsage {
                    turn,
                    call_in_turn,
                    input_tokens: usage.input_tokens as u64,
                    output_tokens: usage.output_tokens as u64,
                    cache_read_input_tokens: usage.cache_read_input_tokens as u64,
                    cache_write_input_tokens: usage.cache_write_input_tokens as u64,
                    reasoning_tokens: usage.reasoning_tokens as u64,
                    model: spend.model.clone(),
                    recovery: false,
                    effort: None,
                    input_reported: usage.provenance.input_reported,
                    cache_read_reported: usage.provenance.cache_read_reported,
                    cache_write_reported: usage.provenance.cache_write_reported,
                    cas_recorded: true,
                    compaction: true,
                },
            ))
            .await?;
        Ok(())
    }

    /// Append one HookSignal per hook outcome (per-hook attribution). Skips
    /// bare Allow — it is derivable from absence (no HookSignal ⟹ every
    /// configured hook allowed). For a hook error the effective verdict comes
    /// from verdict_on_hook_error (the single fail-closed source), so the
    /// durable record can never disagree with what combine_verdicts actually did.
    /// turn/call_in_turn come from the in-memory OL; tool_name is None for
    /// non-tool events. Best-effort: a store error is logged, not fatal
    /// (hook audit must not crash the run).
    pub(crate) async fn append_hook_signals(
        &self,
        session: SessionId,
        event: HookEvent,
        tool_name: Option<&str>,
        outcomes: &[HookOutcome],
    ) {
        record_hook_signals(
            self.store.as_ref(),
            &self.observability,
            &self.events,
            session,
            event,
            tool_name,
            outcomes,
        )
        .await;
    }

    /// Append a meta-user reminder event to the session log. The model sees
    /// this in its conversation assembly as a user-role reminder, while the
    /// transcript view skips it so it does not pollute the chat screen.
    pub(crate) async fn append_meta_user(
        &self,
        session: SessionId,
        text: String,
    ) -> Result<(), RunError> {
        self.store
            .append(new_event(session, SessionEvent::MetaUser { text }))
            .await?;
        Ok(())
    }
}

/// Build a SessionLogEntry with a fresh id and wall-clock timestamp.
/// SessionStore sets prev_hash during append.
pub(crate) fn new_event(session: SessionId, kind: SessionEvent) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session,
        ts: now_ts(),
        prev_hash: None,
        event: kind,
    }
}

fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
