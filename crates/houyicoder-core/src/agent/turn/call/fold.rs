//! Stream event folding, truncation classification, and length-recovery hint
//! emission for a single model call.

#[cfg(test)]
mod tests;

use houyicoder_api::agent_event::{EventHandler, ResponseStreamEvent};
use houyicoder_context::{SessionEvent, SessionId, TruncationSignal};
use houyicoder_protocol::llm::{CompletionResponse, LlmEvent, OutputItem, ProviderError};

use super::stream_fold::{HeldDelta, MalformedCall, StreamFold};
use crate::agent::Tokenizer;
use crate::agent::truncation::{classify_truncation_signal, is_length_reason};
use crate::agent::{RunError, Runner, new_event};

/// Normalize the finish reason and classify silent truncation on a completed
/// stream fold, returning the raw provider finish reason, the self-counted
/// output tokens, and the truncation signal.
pub(super) fn classify_stream_truncation(
    state: &mut StreamFold,
    max_output_tokens: u32,
) -> (Option<String>, u32, TruncationSignal) {
    let raw_finish_reason = state.finish_reason.clone();
    if let Some(reason) = &state.finish_reason
        && reason != "length"
        && is_length_reason(reason)
    {
        state.finish_reason = Some("length".into());
    }
    let self_count_output_tokens = Tokenizer::new().count(&state.assistant_text);
    let mut truncation_signal = TruncationSignal::None;
    if state.finish_reason.as_deref() != Some("length") {
        truncation_signal = classify_truncation_signal(
            &state.assistant_text,
            &state.usage,
            self_count_output_tokens,
            max_output_tokens,
        );
        if truncation_signal != TruncationSignal::None {
            state.finish_reason = Some("length".into());
        }
    }
    (
        raw_finish_reason,
        self_count_output_tokens,
        truncation_signal,
    )
}

/// Append a user-visible truncation notice when length recovery is exhausted.
pub(super) fn note_exhausted_truncation(state: &mut StreamFold) {
    if state.finish_reason.as_deref() != Some("length") {
        return;
    }
    if state.assistant_text.is_empty() {
        state.assistant_text = if state.reasoning.is_empty() {
            "*(output truncated at the token cap — no reply produced after recovery)*".to_string()
        } else {
            "*(the model reasoned but produced no answer before the token cap — recovery exhausted)*"
                .to_string()
        };
    } else {
        state
            .assistant_text
            .push_str("\n\n*…output truncated at the token cap — recovery exhausted.*");
    }
}

impl Runner {
    /// Drop the tool calls a reply cut at the token cap left unusable. A call
    /// whose arguments were still streaming when the cap hit arrives with an
    /// empty or partial object, so it cannot satisfy its tool's required
    /// arguments and could not run even if it were kept. Keeping it would also
    /// record a call the model did not finish making: the continuation restates
    /// the whole call, so the kept fragment would shadow the real one.
    pub(super) fn drop_cut_tool_calls(&self, state: &mut StreamFold) {
        state.malformed_calls.clear();
        let total = state.tool_calls.len();
        state.tool_calls.retain(|item| match item {
            OutputItem::ToolCall {
                id, name, input, ..
            } => {
                let complete = self
                    .tools
                    .get(name)
                    .is_none_or(|tool| tool.invalid_required_arguments(input).is_empty());
                if !complete {
                    tracing::debug!(call_id = %id, tool = %name, "dropped a tool call the token cap cut");
                }
                complete
            }
            _ => true,
        });
        let dropped = total - state.tool_calls.len();
        if dropped > 0 {
            tracing::debug!(dropped, "a reply cut at the cap left incomplete tool calls");
        }
    }

    /// Append the resume-direct hint as a persisted MetaUser event so the
    /// next serve picks it up and the model continues the cut reply.
    ///
    /// A reply that spent its whole budget on reasoning with no visible body is
    /// the exception. The next request does not carry that reasoning back, so a
    /// mid-thought hint would make the model re-derive the same thinking from
    /// scratch and hit the cap again. When the cut was reasoning only, the
    /// hint asks it to converge instead, trimming the internal reasoning and
    /// putting the conclusion or the next call out directly.
    pub(super) async fn append_resume_hint(
        &self,
        session: SessionId,
        reasoning_only: bool,
    ) -> Result<(), RunError> {
        let text = resume_hint_text(reasoning_only);
        self.store
            .append(new_event(
                session,
                SessionEvent::MetaUser {
                    text: text.to_string(),
                },
            ))
            .await?;
        Ok(())
    }
}

/// Build the MetaUser notice for a normal turn that emitted malformed tool
/// arguments. Each entry names the tool and the parser error so the model can
/// resend valid JSON on the next call.
pub(super) fn malformed_tool_notice(calls: &[MalformedCall]) -> Option<String> {
    if calls.is_empty() {
        return None;
    }
    let details = calls
        .iter()
        .map(|call| format!("{} ({})", call.name, call.error))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Tool call arguments were not valid JSON for {details}. The malformed calls were discarded and no tool ran. Resend each tool call with valid JSON arguments."
    ))
}

/// The continuation hint for a length cut, the ordinary mid-thought resume,
/// or, when the cut spent its whole budget on reasoning with no visible body,
/// a prompt to converge instead. The old reasoning is not carried back, so
/// rethinking it would only hit the cap again.
pub(super) fn resume_hint_text(reasoning_only: bool) -> &'static str {
    const HINT: &str = "Output token limit hit. Resume directly — no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened. Break remaining work into smaller pieces.";
    const REASONING_HINT: &str = "The last reply spent its whole output budget on internal reasoning and produced no visible answer; that reasoning was not kept, so rethinking it from scratch would only hit the cap again. Cut the internal reasoning short and output the conclusion, the next tool call, or a concise summary, working in smaller pieces.";
    if reasoning_only { REASONING_HINT } else { HINT }
}

impl Runner {
    /// Fold one streamed LlmEvent into turn state and emit response events.
    /// A ProviderError event is terminal for the turn.
    pub(super) async fn fold_event(
        &self,
        ev: LlmEvent,
        state: &mut StreamFold,
        session: SessionId,
        response_handler: Option<&dyn EventHandler<ResponseStreamEvent>>,
    ) -> Result<(), RunError> {
        match ev {
            LlmEvent::TextDelta { text, .. } => {
                state.assistant_text.push_str(&text);
                if state.is_holding() {
                    if state.hold(HeldDelta::Text(text)) {
                        self.release_held(state, session, response_handler).await?;
                    }
                    return Ok(());
                }
                self.emit_text_delta(session, response_handler, text)
                    .await?;
            }
            LlmEvent::ReasoningDelta { text, .. } => {
                state.reasoning.push(text.clone());
                if state.is_holding() {
                    if state.hold(HeldDelta::Reasoning(text)) {
                        self.release_held(state, session, response_handler).await?;
                    }
                    return Ok(());
                }
                if let Some(handler) = response_handler {
                    handler.handle(ResponseStreamEvent::ReasoningDelta { text });
                }
            }
            // The arguments of a tool call are model output, and a call that
            // writes a large file streams them for many seconds. Forwarding
            // each fragment keeps a live view's own clock honest: without it
            // the view sees silence while the model is writing, and reports a
            // stall on a turn that is going as expected.
            LlmEvent::ToolInputDelta { text, .. } => {
                self.release_held(state, session, response_handler).await?;
                if let Some(handler) = response_handler {
                    handler.handle(ResponseStreamEvent::ToolInputDelta { text });
                }
            }
            LlmEvent::ToolCall { id, name, input } => {
                self.release_held(state, session, response_handler).await?;
                state
                    .tool_calls
                    .push(OutputItem::ToolCall { id, name, input });
            }
            LlmEvent::MalformedToolCall {
                id, name, error, ..
            } => {
                self.release_held(state, session, response_handler).await?;
                state
                    .malformed_calls
                    .push(MalformedCall { id, name, error });
            }
            LlmEvent::Finish { reason, usage: u } => {
                if let Some(u) = u {
                    state.usage = u;
                }
                state.finish_reason = Some(reason);
            }
            LlmEvent::ProviderError { .. } => {
                return Err(RunError::ProviderFatal(ProviderError::Unknown(
                    "provider error event mid-stream".into(),
                )));
            }
            LlmEvent::TextStart { .. }
            | LlmEvent::TextEnd { .. }
            | LlmEvent::ReasoningStart { .. }
            | LlmEvent::ReasoningEnd { .. }
            | LlmEvent::ToolInputStart { .. }
            | LlmEvent::ToolInputEnd { .. }
            | LlmEvent::ToolResult { .. }
            | LlmEvent::ToolError { .. }
            | LlmEvent::StepStart { .. }
            | LlmEvent::StepFinish { .. } => {}
        }
        Ok(())
    }

    /// Commit the call's output as it stands: release anything held back,
    /// then append the response the fold has built. Every path that keeps a
    /// call's output goes through here, so a held fragment can never be
    /// recorded in the message without first reaching the live view.
    pub(super) async fn commit_reply(
        &self,
        state: &mut StreamFold,
        session: SessionId,
        response_handler: Option<&dyn EventHandler<ResponseStreamEvent>>,
        model: &str,
    ) -> Result<CompletionResponse, RunError> {
        self.release_held(state, session, response_handler).await?;
        let response = state.clone().into_response(model.to_string());
        self.append_response_events(session, &response).await?;
        Ok(response)
    }

    /// Commit a finished call, reporting whether it ended silently. A silent
    /// ending leaves no assistant message: the notification it answered stays
    /// the newest user-side text, and the next message merges into it. The
    /// caller still records the call's cost either way.
    pub(super) async fn commit_final(
        &self,
        mut state: StreamFold,
        session: SessionId,
        response_handler: Option<&dyn EventHandler<ResponseStreamEvent>>,
        model: &str,
    ) -> Result<(CompletionResponse, bool), RunError> {
        if state.ended_silently() {
            return Ok((state.into_response(model.to_string()), true));
        }
        let response = self
            .commit_reply(&mut state, session, response_handler, model)
            .await?;
        Ok((response, false))
    }

    /// Release what a possibly-silent call held back, in the order it
    /// arrived, and stream normally from here on. A no-op once nothing is
    /// held, so every path that commits the call's output can call it.
    pub(super) async fn release_held(
        &self,
        state: &mut StreamFold,
        session: SessionId,
        response_handler: Option<&dyn EventHandler<ResponseStreamEvent>>,
    ) -> Result<(), RunError> {
        for delta in state.take_held() {
            match delta {
                HeldDelta::Text(text) => {
                    self.emit_text_delta(session, response_handler, text)
                        .await?;
                }
                HeldDelta::Reasoning(text) => {
                    if let Some(handler) = response_handler {
                        handler.handle(ResponseStreamEvent::ReasoningDelta { text });
                    }
                }
            }
        }
        Ok(())
    }

    /// Send one fragment of reply text to the live view and the log.
    async fn emit_text_delta(
        &self,
        session: SessionId,
        response_handler: Option<&dyn EventHandler<ResponseStreamEvent>>,
        text: String,
    ) -> Result<(), RunError> {
        if let Some(handler) = response_handler {
            handler.handle(ResponseStreamEvent::AssistantTextDelta { text: text.clone() });
        }
        self.store
            .append(new_event(
                session,
                SessionEvent::AssistantTextDelta { text },
            ))
            .await?;
        Ok(())
    }
}
