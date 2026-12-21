//! Streaming model calls, request preflight, and context overflow recovery.
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use houyicoder_context::{SessionEvent, SessionId};
use houyicoder_protocol::frontend::model::SpeedMode;
use houyicoder_protocol::llm::{
    CompletionResponse, EffortLevel, LlmEvent, ModelSettings, ProviderError, Usage,
};

use crate::agent::compaction::SuppressionCause;
use crate::agent::context::AssembledContext;
use crate::agent::model_window::fill_omitted_usage;
use crate::agent::{RequestInferenceConfig, RunError, Runner, new_event, obs_wire};
use houyicoder_api::agent_event::LivenessPhase;

use super::stream_fold;
use crate::agent::append::timing::{
    BlockSpans, ModelStepTimingFields, RequestClock, is_first_output,
};
use crate::agent::apply_effort_settings;
use crate::agent::compaction::pre_flight_threshold;
use crate::agent::resolve_applied_effort;
use fold::{classify_stream_truncation, malformed_tool_notice, note_exhausted_truncation};
use std::time::Duration;
use std::time::Instant;
use stream_fold::StreamFold;
use tokio::time::sleep;

mod fold;
mod request;
mod stream_recovery;
#[cfg(test)]
mod tests;
pub(in crate::agent) use request::request_output_cap;
use stream_recovery::{StreamRecovery, retry_wait, stall_recovery};

/// What the stream select produced on one loop turn, so the recovery a stall
/// needs is handled once for both triggers rather than duplicated per branch.
enum StreamStep {
    /// A decoded event to fold.
    Event(LlmEvent),
    /// The stream ended cleanly.
    Done,
    /// A retryable transport error, carrying the error so its server-directed
    /// retry delay is honored.
    Recover(ProviderError),
}

/// Max gap between stream chunks before the run aborts the call as a stall
/// (dead socket / half-open gateway). On by default; without it a dead socket
/// hangs the run forever unless the user presses Esc. It sits just above the
/// transport read timeout so that timer fires first and surfaces the specific
/// transport error, leaving this one a backstop for a socket that never trips
/// the transport. Tests use a tiny value so the stall path runs instantly, a
/// normal test stream emits chunks far faster than 50ms, so only a truly
/// pending stream (no chunks at all) trips it.
#[cfg(not(test))]
fn stream_idle_timeout() -> Duration {
    Duration::from_secs(95)
}
#[cfg(test)]
fn stream_idle_timeout() -> Duration {
    Duration::from_millis(50)
}

/// What one logical turn's model calls returned, and what they billed.
///
/// A turn usually makes one call, but a reply cut at the output cap is
/// recovered by re-calling, so a turn can bill several. The usage here covers
/// every call the turn accounted for, which lets the drive loop fold a turn's
/// whole cost once instead of counting the recovery retries somewhere else.
pub(crate) struct TurnCall {
    /// The response the turn ended on, or None when the run or the turn was
    /// cancelled before one arrived.
    pub response: Option<CompletionResponse>,
    /// The tokens the turn's calls billed, or None for a turn that ended
    /// without recording a call. A cancelled turn leaves no usage record
    /// behind, so a zero here would state a measured cost nobody measured and
    /// would reset the window footprint the status bar reads.
    pub usage: Option<Usage>,
    /// Whether a turn background endings opened ended this call silently.
    pub silent: bool,
    /// Model-facing notice for malformed tool arguments, delivered after the
    /// response's valid tools complete so history pairing stays legal.
    pub malformed_notice: Option<String>,
}

impl TurnCall {
    /// A turn that has not recorded a call yet.
    fn started() -> Self {
        Self {
            response: None,
            usage: None,
            silent: false,
            malformed_notice: None,
        }
    }

    /// Fold one call's usage into the turn's total, which starts at the turn's
    /// first recorded call.
    fn account(&mut self, usage: &Usage) {
        match &mut self.usage {
            Some(total) => accumulate_usage(total, usage),
            slot => *slot = Some(usage.clone()),
        }
    }
}

impl Runner {
    /// Freeze the inference config and assemble one request's context.
    ///
    /// The caller freezes the snapshot first because a model switch resets
    /// the cached-prefix decisions there, and a fold plan and the request it
    /// serves must read one model.
    pub(crate) fn assemble_request(
        &self,
        inference: RequestInferenceConfig,
        events: &[houyicoder_context::SessionLogEntry],
        manifest: Option<&houyicoder_context::CheckpointManifest>,
        continuation: bool,
    ) -> (RequestInferenceConfig, AssembledContext) {
        let parts = self.assembly_parts();
        self.context_builder
            .set_model_window(inference.context_window);
        self.context_builder.set_model_reasoning(&inference.model);
        let assembled = self.context_builder.build_for_turn(
            events,
            manifest,
            Some(self.store.backend()),
            &parts.input(),
            continuation,
        );
        (inference, assembled)
    }

    /// One streaming model call sequence: re-assemble the event log, build the
    /// request, drive the stream, and fold it into a response. Retry wraps
    /// establishment; once an event lands, a mid-stream error re-opens (no
    /// visible body) or resumes as a length cut. Spent retries fail the call.
    ///
    /// The result reports the turn's calls and their usage; the caller folds
    /// that usage, so a recovery retry reaches the run and session totals.
    ///
    /// Pre-flight (fail-closed): a context over the absolute reserve is
    /// compressed before sending. An overflow response compresses and
    /// retries (bounded 2); no progress fails closed.
    #[expect(clippy::too_many_lines, reason = "long by design, kept whole")]
    #[expect(clippy::cognitive_complexity, reason = "inherent dispatch complexity")]
    pub(crate) async fn model_call_stream(
        &self,
        session: SessionId,
        turn: u32,
        max_turns: u32,
        token: &CancellationToken,
        turn_token: &CancellationToken,
    ) -> Result<TurnCall, RunError> {
        const MAX_OVERFLOW_RETRIES: u32 = 2;

        // The durable start marker keeps its boundary even on a failed call.
        obs_wire::start_turn(&self.observability);
        self.repair_turn_start_suppression();
        self.append_turn_started(session).await?;

        let mut overflow_retries = 0u32;
        let mut oversized_folds = 0u32;
        // Proactive compaction gets one chance per turn.
        let mut economy_fired_this_turn = false;
        // Keep a cut reply and continue it; bound repeated cuts.
        const MAX_LENGTH_RETRIES: u32 = 3;
        let mut length_retries = 0u32;
        let mut call = TurnCall::started();
        let mut request_clock = RequestClock::start();
        let mut silent_window = self.take_silent_window();
        'outer: loop {
            let snapshot = self.store.current_view(session).await?;
            // The snapshot resets decisions on a model switch; the fold plan
            // and the request it serves then read one frozen model.
            let inference = self.snapshot_inference();
            // The selection runs once: the plan and the request must see the
            // same events, and a plan over the raw log would treat events a
            // compaction already folded out as reclaimable.
            let selected = self
                .prepare_turn_events(session, &snapshot, &inference.model)
                .await?;
            let (mut inference, assembled) =
                self.assemble_request(inference, &selected, None, length_retries > 0);
            // Capture before assembled.messages moves into the request;
            // token_count() can't run after that. Fallback for
            // provider-omits-usage, passed to record_turn at turn end.
            let estimated_input_tokens = assembled.measurement.token_count();
            // One figure serves the gauge and the compaction gate: the
            // measured value stays reported while the estimate stays at or
            // below it, and an estimate above it is reported as estimated.
            let occupancy = self.record_assembled_occupancy(estimated_input_tokens);
            let conservative_input_tokens = occupancy.tokens;
            // The two-tier output cap. A normal step asks for a working cap, not
            // the model's full ceiling, so the near-cap detector's threshold
            // stays within reach of a real reply. A step retried from a length
            // cut asks for more, bounded by what the model supports and what
            // the window can still hold after the input. This per-step cap is
            // what the request body sends and what the near-cap detector
            // measures against, while the model pane shows the model's own
            // ceiling, a different question, so the two need not match.
            inference.max_output_tokens = request_output_cap(
                inference.max_output_tokens,
                inference.context_window,
                estimated_input_tokens,
                length_retries > 0,
            );

            // Pre-flight: an absolute reserve (response room, capped, +
            // estimation margin) beats a 95% ratio, which on a 200k window
            // left only 10k headroom. Fail closed so an oversized request
            // never reaches the provider. The window and the output cap come
            // frozen on the inference snapshot, so the gate and the request
            // body read one value for this step.
            let window = inference.context_window;
            if window > 0 {
                // The reserve uses the frozen output cap, the same value the
                // request body sends, so the room the gate reserves matches
                // the room the request asks for.
                let threshold = pre_flight_threshold(window, inference.max_output_tokens);
                // How many turns the run can still take; the economy gate below
                // reads it to judge whether a compaction pays back.
                let remaining = max_turns.saturating_sub(turn);
                // The economy band needs the user turn's first model call, or a dead
                // cache. The per-call counter resets per model call, so the
                // user-turn count is the one that tells a tool step apart.
                let at_turn_start = self.at_user_turn_start(length_retries);
                let soft_allowed = at_turn_start || !self.cached_prefix.cache_live();
                if !economy_fired_this_turn
                    && self.compaction_due(
                        conservative_input_tokens,
                        window,
                        remaining,
                        assembled.measurement.retained_context_tokens(),
                        soft_allowed,
                    )
                {
                    // Mark before the await so a re-entry cannot re-fire.
                    economy_fired_this_turn = true;
                    let progress = tokio::select! {
                        biased;
                        _ = token.cancelled() => return Ok(call),
                        _ = turn_token.cancelled() => return Ok(call),
                        p = self.compress(session) => p?,
                    };
                    if progress {
                        // Time the rebuilt request, not the compaction.
                        request_clock = RequestClock::start();
                        continue 'outer;
                    }
                }
                if conservative_input_tokens > threshold {
                    if overflow_retries >= MAX_OVERFLOW_RETRIES {
                        return Err(RunError::ContextOverflowBounded {
                            retries: overflow_retries,
                            enforced_limit: None,
                        });
                    }
                    let progress = tokio::select! {
                        biased;
                        // compress is another LLM call on the run chain —
                        // abortable like stream.next(), not a bare await. A
                        // provider stall here otherwise hangs the run past
                        // the sandbox fence with no Esc path.
                        _ = token.cancelled() => return Ok(call),
                        _ = turn_token.cancelled() => return Ok(call),
                        p = self.compress(session) => p?,
                    };
                    if !progress {
                        if self
                            .fold_oversized_retry(
                                session,
                                &selected,
                                &inference.model,
                                &mut oversized_folds,
                            )
                            .await?
                        {
                            request_clock = RequestClock::start();
                            continue 'outer;
                        }
                        // All-Verbatim and still over ceiling: a re-loop
                        // would not shrink. Sticky-suppress so the next
                        // turn does not retry pointlessly.
                        self.set_compaction_suppression(
                            SuppressionCause::NoProgress.suppression_state(),
                        );
                        return Err(RunError::ContextOverflowNoProgress);
                    }
                    overflow_retries += 1;
                    request_clock = RequestClock::start();
                    continue 'outer;
                }
            }

            let active_model = inference.model.clone();
            let mut settings = ModelSettings {
                max_output_tokens: Some(inference.max_output_tokens),
                ..Default::default()
            };
            // Per-request effort, resolved from the frozen snapshot (not the
            // live state) + the catalog + per-model default, then lowered to
            // the dialect's fields. Reads no stale construction-time value.
            // The same resolved level lands on the durable TurnUsage, so each
            // turn is attributed to the effort that actually ran.
            let applied_effort = resolve_applied_effort(
                &active_model,
                inference.effort,
                self.catalog_resolver.as_deref(),
            );
            apply_effort_settings(&mut settings, &active_model, applied_effort);
            // Observability at the effort inflection point: /debug raises the
            // level to surface this. Trajectory (durable log) does not collect
            // tracing — this is the runtime-only view of what the request sends.
            tracing::debug!(
                model = %active_model,
                applied_effort = ?applied_effort,
                reasoning_effort = ?settings.reasoning_effort,
                enable_thinking = ?settings.enable_thinking,
                "effort resolved for request"
            );
            // Fast lowers to the provider's fast service tier on models that
            // declare one. The apply path clamps an unsupported Fast to
            // Standard, so a Fast snapshot value means the model accepts it.
            if inference.speed == SpeedMode::Fast {
                settings.speed = Some(SpeedMode::Fast);
            }
            let request = self.build_request(&active_model, assembled, settings);
            let provider = self.provider.clone();
            let response_handler = self.events.response_stream_handler();
            let sink = response_handler.as_deref();
            let model = inference.model.as_str();
            let max_attempts = self.config.retry.max_attempts.max(1);

            // Retry-to-first-event: a retryable transport error before any event
            // retries the stream call; a non-retryable error is fatal; an empty
            // stream is a completed (empty) turn. After the first event, no retry.
            let mut attempts = 0u32;
            // Wall-clock for this round-trip, measured per 'outer iteration
            // (fresh each retry so attempt 2/3 do not accumulate 1's time).
            // First provider.stream call → stream end (Finish event); covers
            // transport retries inside the first-event loop (without_retries
            // would split those off — deferred, passed 0).
            // Body-size serialization is preparation, not send time.
            request_clock.note_sent(&request);
            let api_start = Instant::now();
            tracing::debug!(
                attempt = attempts,
                overflow_retries,
                "start stream round-trip"
            );
            let mut stream = provider.stream(request.clone());
            tracing::debug!("stream opened");
            let first = loop {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => return Ok(call),
                    _ = turn_token.cancelled() => return Ok(call),
                    item = stream.next() => match item {
                        Some(Ok(ev)) => {
                            request_clock.first_event();
                            tracing::debug!(elapsed = ?api_start.elapsed(), "first event received");
                            break Some(ev);
                        }
                        Some(Err(e)) if e.retryable() && attempts + 1 < max_attempts => {
                            attempts += 1;
                            // Exponential backoff with jitter; a server Retry-After
                            // (429) bypasses the backoff ceiling so a rate-limited
                            // account is polled after the server's window, not every
                            // max-delay tick.
                            let wait = self.config.retry.delay_for(attempts, e.retry_after_delay());
                            tracing::debug!(attempt = attempts, wait = ?wait, "retrying after error");
                            if !retry_wait(wait, token, turn_token).await {
                                return Ok(call);
                            }
                            // A new send: its own wait, body size, and
                            // header clock, not the failed attempt's.
                            request_clock.note_sent(&request);
                            stream = provider.stream(request.clone());
                            continue;
                        }
                        // Overflow handler: compress and retry (bounded).
                        // ContextOverflow is not retryable, so without this
                        // branch it would hit the fatal path below and brick
                        // the session. When the provider's error body named
                        // the real enforced limit, record it for the model so
                        // the catalog self-corrects: the next resolution trusts
                        // the provider's enforced value over the static table.
                        Some(Err(ProviderError::ContextOverflow { enforced_limit })) => {
                            // Attribute the overflow to the model the request
                            // used (the frozen snapshot), not the live state:
                            // a mid-run switch must not record the old
                            // request's enforced limit onto the new model.
                            let active = inference.model.clone();
                            // An unnamed provider limit still rejected this
                            // request. Learn a conservative window from its
                            // measured input so later gates converge.
                            self.learn_overflow_window(
                                &active,
                                conservative_input_tokens,
                                enforced_limit,
                            );
                            if overflow_retries >= MAX_OVERFLOW_RETRIES {
                                return Err(RunError::ContextOverflowBounded {
                                    retries: overflow_retries,
                                    enforced_limit,
                                });
                            }
                            let progress = tokio::select! {
                                biased;
                                // compress is another LLM call on the run chain —
                                // abortable like stream.next(), not a bare await. A
                                // provider stall here otherwise hangs the run past
                                // the sandbox fence with no Esc path.
                                _ = token.cancelled() => return Ok(call),
                                _ = turn_token.cancelled() => return Ok(call),
                                p = self.compress(session) => p?,
                            };
                            if !progress {
                                if self
                                    .fold_oversized_retry(
                                        session,
                                        &selected,
                                        &active,
                                        &mut oversized_folds,
                                    )
                                    .await?
                                {
                                    request_clock = RequestClock::start();
                                    continue 'outer;
                                }
                                self.set_compaction_suppression(
                                    SuppressionCause::NoProgress.suppression_state(),
                                );
                                return Err(RunError::ContextOverflowNoProgress);
                            }
                            overflow_retries += 1;
                            // The compact folded the listing out; re-announce it.
                            self.inject_skill_listing_and_body(session).await?;
                            request_clock = RequestClock::start();
                            continue 'outer;
                        }
                        Some(Err(e)) => return Err(RunError::ProviderFatal(e)),
                        None => break None,
                    },
                    _ = sleep(stream_idle_timeout()) => {
                        tracing::debug!(elapsed = ?api_start.elapsed(), "stall retry (no chunk for idle timeout)");
                        if attempts + 1 < max_attempts {
                            attempts += 1;
                            let wait = self.config.retry.delay_for(attempts, None);
                            if !retry_wait(wait, token, turn_token).await {
                                return Ok(call);
                            }
                            // A new send: its own wait, body size, and
                            // header clock, not the failed attempt's.
                            request_clock.note_sent(&request);
                            stream = provider.stream(request.clone());
                            continue;
                        }
                        return Err(RunError::ProviderFatal(ProviderError::Network));
                    }
                }
            };

            let request_timing = request_clock.timing();
            let mut state = StreamFold::holding(silent_window);
            let mut first_token_elapsed: Option<u64> = None;
            let mut blocks = BlockSpans::default();
            // Process events as they arrive so response handlers and the log
            // observe each delta without waiting for stream completion.
            if let Some(ev) = first {
                self.heartbeat(LivenessPhase::Streaming);
                blocks.note(&ev);
                if is_first_output(&ev) {
                    first_token_elapsed = Some(api_start.elapsed().as_millis() as u64);
                }
                self.fold_event(ev, &mut state, session, sink).await?;
            }
            loop {
                let step = tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        self.commit_reply(&mut state, session, sink, model).await?;
                        return Ok(call);
                    }
                    _ = turn_token.cancelled() => {
                        // Per-turn abort mid-stream: flush partial; drive loop appends marker + next turn.
                        self.commit_reply(&mut state, session, sink, model).await?;
                        return Ok(call);
                    }
                    ev = stream.next() => match ev {
                        Some(Ok(e)) => StreamStep::Event(e),
                        Some(Err(e)) if e.retryable() => StreamStep::Recover(e),
                        Some(Err(e)) => return Err(RunError::ProviderFatal(e)),
                        None => StreamStep::Done,
                    },
                    // A silent socket recovers the way a retryable transport
                    // error does, so a stall is not fatal on its own.
                    _ = sleep(stream_idle_timeout()) => StreamStep::Recover(ProviderError::Network),
                };
                let ev = match step {
                    StreamStep::Event(ev) => ev,
                    StreamStep::Done => break,
                    StreamStep::Recover(e) => {
                        match stall_recovery(
                            !state.assistant_text.is_empty(),
                            attempts,
                            max_attempts,
                            length_retries,
                            MAX_LENGTH_RETRIES,
                        ) {
                            StreamRecovery::Reopen => {
                                attempts += 1;
                                let wait =
                                    self.config.retry.delay_for(attempts, e.retry_after_delay());
                                if !retry_wait(wait, token, turn_token).await {
                                    return Ok(call);
                                }
                                state = StreamFold::holding(silent_window);
                                blocks = BlockSpans::default();
                                first_token_elapsed = None;
                                stream = provider.stream(request.clone());
                                continue;
                            }
                            StreamRecovery::ResumeLength => {
                                let wait = self.config.retry.delay_for(1, e.retry_after_delay());
                                if !retry_wait(wait, token, turn_token).await {
                                    // Cancelled mid-backoff: keep the partial
                                    // body the user already saw before returning.
                                    self.commit_reply(&mut state, session, sink, model).await?;
                                    return Ok(call);
                                }
                                state.finish_reason = Some("length".to_string());
                                break;
                            }
                            StreamRecovery::Fatal => {
                                // Retries exhausted: keep any partial body, then
                                // fail rather than hang.
                                self.commit_reply(&mut state, session, sink, model).await?;
                                return Err(RunError::ProviderFatal(e));
                            }
                        }
                    }
                };
                self.heartbeat(LivenessPhase::Streaming);
                blocks.note(&ev);
                if first_token_elapsed.is_none() && is_first_output(&ev) {
                    first_token_elapsed = Some(api_start.elapsed().as_millis() as u64);
                }
                self.fold_event(ev, &mut state, session, sink).await?;
            }
            let (reasoning_ms, response_ms) = (blocks.reasoning_ms(), blocks.response_ms());
            let server_measured = state.usage.provenance.input_reported
                || state.usage.provenance.cache_read_reported
                || state.usage.provenance.cache_write_reported
                || state.usage.output_tokens > 0
                || state.usage.input_tokens > 0;
            // Missing provider usage falls back to the request estimate.
            fill_omitted_usage(&mut state.usage, estimated_input_tokens);
            let (raw_finish_reason, self_count_output_tokens, truncation_signal) =
                classify_stream_truncation(&mut state, inference.max_output_tokens);
            if state.finish_reason.as_deref() == Some("length") {
                state.malformed_calls.clear();
            }
            // Withhold the visible truncation notice until recovery is
            // exhausted; the next request continues from the saved partial.
            if state.finish_reason.as_deref() == Some("length")
                && length_retries < MAX_LENGTH_RETRIES
            {
                length_retries += 1;
                self.store
                    .append(new_event(
                        session,
                        SessionEvent::TruncationVerdict {
                            raw_finish_reason,
                            normalized_reason: state.finish_reason.clone(),
                            signal: truncation_signal,
                            server_output_tokens: state.usage.output_tokens,
                            self_count_output_tokens,
                            max_output_tokens: inference.max_output_tokens,
                            recovery_attempts: length_retries,
                            recovery_fired: true,
                        },
                    ))
                    .await?;
                self.drop_cut_tool_calls(&mut state);
                silent_window = false;
                let partial = self.commit_reply(&mut state, session, sink, model).await?;
                // Record the partial call's cost before the nudge (the nudge
                // is the next call's input; the usage is this call's). A
                // length-recovery retry burns real tokens — and each retry's
                // input grows, since the partial reply + nudge are appended
                // before the re-call. Without this the worst offenders (long
                // replies that retry 1-3x) are the least visible in /cost +
                // /trajectory, and the self-evolution loop can't mine
                // truncation-retry waste. recovery=true marks this as a retry
                // continuation so the cost is queryable per-call.
                obs_wire::record_turn(
                    &self.observability,
                    &partial.model,
                    &partial.usage,
                    estimated_input_tokens,
                    api_start.elapsed().as_millis() as u64,
                    window,
                    inference.max_output_tokens,
                );
                // The cut call is part of the turn the re-call continues, so it
                // joins the turn's total here when the endpoint measured it; an
                // abnormal mid-stream drop with no usage chunk is skipped so its
                // omitted flags do not clear the session's cache provenance.
                if server_measured {
                    call.account(&partial.usage);
                }
                let total_dur_ms = api_start.elapsed().as_millis() as u64;
                let decode_dur_ms =
                    first_token_elapsed.map(|ttft| total_dur_ms.saturating_sub(ttft));
                if let Err(e) = self
                    .append_model_step_timing(
                        session,
                        ModelStepTimingFields {
                            total_ms: total_dur_ms,
                            ttft_ms: first_token_elapsed,
                            decode_ms: decode_dur_ms,
                            reasoning_ms,
                            response_ms,
                            request: request_timing,
                        },
                    )
                    .await
                {
                    tracing::debug!("timing append failed: {e}");
                }
                self.append_turn_usage(
                    session,
                    &partial.model,
                    &partial.usage,
                    true,
                    applied_effort.map(EffortLevel::label),
                )
                .await?;
                // The break detector reads the previous completion clock, so
                // the cache state advances after the usage is recorded.
                self.record_turn_cache(&partial.usage);
                // A reply cut with no visible body but reasoning spent means the
                // whole budget went into thinking the model cannot see on the
                // next request, so a mid-thought nudge would send it to
                // re-derive from scratch. Ask it to converge instead. Content,
                // not delta count, tells whether reasoning was actually spent.
                let reasoning_only = state.assistant_text.is_empty()
                    && state.reasoning.iter().any(|chunk| !chunk.is_empty());
                self.append_resume_hint(session, reasoning_only).await?;
                continue 'outer;
            }
            note_exhausted_truncation(&mut state);
            // Terminal verdict: covers both recovery-exhausted (normalized
            // reason is length, recovery_attempts at the cap) and clean
            // success (normalized reason is stop, recovery_attempts is however
            // many recoveries fired before the clean stop). The data
            // distinguishes the two cases — no separate emission needed.
            let normalized_reason = state.finish_reason.clone();
            let server_output_tokens = state.usage.output_tokens;
            let malformed_notice = malformed_tool_notice(&state.malformed_calls);
            let (response, silent) = self.commit_final(state, session, sink, model).await?;
            self.store
                .append(new_event(
                    session,
                    SessionEvent::TruncationVerdict {
                        raw_finish_reason,
                        normalized_reason,
                        signal: truncation_signal,
                        server_output_tokens,
                        self_count_output_tokens,
                        max_output_tokens: inference.max_output_tokens,
                        recovery_attempts: length_retries,
                        recovery_fired: false,
                    },
                ))
                .await?;
            // Record per-turn usage: response.usage (provider-measured,
            // primary) and estimated_input_tokens (local tiktoken, fallback
            // when the provider omits usage). Co-located with the
            // TruncationVerdict so a replay sees them adjacent.
            obs_wire::record_turn(
                &self.observability,
                &response.model,
                &response.usage,
                estimated_input_tokens,
                api_start.elapsed().as_millis() as u64,
                window,
                inference.max_output_tokens,
            );
            let total_dur_ms = api_start.elapsed().as_millis() as u64;
            let decode_dur_ms = first_token_elapsed.map(|ttft| total_dur_ms.saturating_sub(ttft));
            if let Err(e) = self
                .append_model_step_timing(
                    session,
                    ModelStepTimingFields {
                        total_ms: total_dur_ms,
                        ttft_ms: first_token_elapsed,
                        decode_ms: decode_dur_ms,
                        reasoning_ms,
                        response_ms,
                        request: request_timing,
                    },
                )
                .await
            {
                tracing::debug!("timing append failed: {e}");
            }
            self.append_turn_usage(
                session,
                &response.model,
                &response.usage,
                false,
                applied_effort.map(EffortLevel::label),
            )
            .await?;
            // The break detector reads the previous completion clock, so the
            // cache state advances after the usage is recorded.
            self.record_turn_cache(&response.usage);
            call.account(&response.usage);
            call.response = Some(response);
            call.silent = silent;
            call.malformed_notice = malformed_notice;
            return Ok(call);
        }
    }
}

impl Runner {
    /// Fold one model call's billed usage into the run total and the shared
    /// session accumulator. No recorded usage leaves both unchanged.
    pub(crate) fn record_call_usage(&self, billed: Option<&Usage>, turn_usage: &mut Usage) {
        let Some(billed) = billed else {
            return;
        };
        accumulate_usage(turn_usage, billed);
        if let Ok(mut acc) = self.usage.lock() {
            acc.record(billed);
        }
    }
}

/// Sum usage across turns. The shared saturating_add folds every field and
/// AND-merges provenance, so a run whose any turn went unreported reads
/// unknown rather than a partial rate.
pub(crate) fn accumulate_usage(total: &mut Usage, turn: &Usage) {
    *total = total.saturating_add(turn);
}
