//! Shared-prefix summary requests.
//!
//! A compaction summary normally runs on its own instructions and empty tool
//! list, so the call misses the prompt cache the turn loop just warmed. This
//! path reads the conversation with the same model, instructions, tools, and
//! assembled history the last turn call cached, without the new turn's
//! unanswered user input, appends the summary instruction, and falls back to
//! the batched summarizer when the reply is unusable.

use houyicoder_context::SessionLogEntry;
use houyicoder_protocol::frontend::model::SpeedMode;
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, InputItem, ModelSettings, OutputItem,
};

use super::manifest::unanswered_user_boundary;
use super::summarization::{contains_tool_markup, extract_text, shared_summary_instruction};
use crate::agent::Runner;
use crate::agent::compaction::manifest::{CompressPolicy, SummarizerSpend};
use crate::agent::effort::{apply_effort_settings, resolve_applied_effort};
use crate::agent::inference::RequestInferenceConfig;
use crate::agent::turn::call::request_output_cap;

/// What the shared-prefix summary pass produced: the summary text when the
/// reply passed validation, and the spend of the call whenever the provider
/// answered. A discarded reply still bills the session, so its usage travels
/// with the fallback the manifest records.
pub(super) struct SharedSummary {
    pub(super) text: Option<String>,
    pub(super) spend: Option<SummarizerSpend>,
}

/// The fixed token estimate of the trailing summary instruction, sized at
/// four bytes per token. The economy gate prices this tail at the full input
/// rate while the shared cached prefix is priced at the cache-read rate. Hook
/// instructions supplied at compaction time are not known when the gate runs
/// and are not counted here.
pub(super) fn instruction_tail_tokens() -> u64 {
    let instruction = shared_summary_instruction(None, CompressPolicy::default().tail_turns);
    (instruction.len() as u64).div_ceil(4)
}

/// Ask the provider to summarize the shared prefix and return the text when it
/// is usable. An installed custom summarizer keeps its own contract, so this
/// path runs only when the runner carries the provider-backed default.
pub(super) async fn summarize(
    runner: &Runner,
    selected: &[SessionLogEntry],
    custom_instructions: Option<&str>,
    tail_turns: usize,
) -> Option<SharedSummary> {
    if !runner.summarizer_is_llm() {
        return None;
    }
    let inference = runner.peek_inference();
    let model = inference.model.clone();
    let request = build_request(runner, inference, selected, custom_instructions, tail_turns);
    let max_output = request.settings.max_output_tokens;
    match runner.provider.complete(request).await {
        Err(error) => {
            tracing::warn!(
                %error,
                "shared-prefix summary call failed; falling back to batched summarizer"
            );
            None
        }
        Ok(response) => {
            let spend = Some(SummarizerSpend {
                model,
                usage: response.usage.clone(),
            });
            match usable_text(&response, max_output) {
                Err(reason) => {
                    tracing::warn!(
                        reason,
                        "shared-prefix summary reply unusable; falling back to batched summarizer"
                    );
                    Some(SharedSummary { text: None, spend })
                }
                Ok(text) => Some(SharedSummary {
                    text: Some(text),
                    spend,
                }),
            }
        }
    }
}

/// Build the completion request whose prefix equals the turn request's prefix
/// and whose trailing user item carries the summary instruction. Providers
/// reject two user items in a row, so the instruction merges into a trailing
/// user item when one is present. That merge rewrites the last item: the two
/// requests share byte for byte everything before it, and the rewritten item
/// holds the latest-user cache breakpoint.
fn build_request(
    runner: &Runner,
    inference: RequestInferenceConfig,
    selected: &[SessionLogEntry],
    custom_instructions: Option<&str>,
    tail_turns: usize,
) -> CompletionRequest {
    let cached = cached_view(selected);
    let (mut inference, assembled) = runner.assemble_summary_request(inference, cached, None);
    // The summary is a step near the window: like the turn request it asks
    // for the working output cap bounded by the room left after the input,
    // rather than the model's full ceiling.
    inference.max_output_tokens = request_output_cap(
        inference.max_output_tokens,
        inference.context_window,
        assembled.measurement.token_count(),
        false,
    );
    let mut settings = ModelSettings {
        max_output_tokens: Some(inference.max_output_tokens),
        ..Default::default()
    };
    let applied_effort = resolve_applied_effort(
        &inference.model,
        inference.effort,
        runner.catalog_resolver.as_deref(),
    );
    apply_effort_settings(&mut settings, &inference.model, applied_effort);
    if inference.speed == SpeedMode::Fast {
        settings.speed = Some(SpeedMode::Fast);
    }
    let mut request = runner.build_request(&inference.model, assembled, settings);
    let instruction = shared_summary_instruction(custom_instructions, tail_turns);
    match request.input.last_mut() {
        Some(InputItem::User { content }) => {
            content.push_str("\n\n");
            content.push_str(&instruction);
        }
        _ => request.input.push(InputItem::User {
            content: instruction,
        }),
    }
    request
}

/// The selected view a summary request reads: the history the last provider
/// call saw, without the trailing unanswered user input a new turn appended.
/// That input has not been sent yet, so keeping it would bill fresh tokens
/// and place the summary instruction behind a rewritten last user item.
fn cached_view(selected: &[SessionLogEntry]) -> &[SessionLogEntry] {
    &selected[..unanswered_user_boundary(selected)]
}

/// The summary text when the reply can serve as one, else why it cannot.
fn usable_text(
    response: &CompletionResponse,
    max_output_tokens: Option<u32>,
) -> Result<String, &'static str> {
    if response
        .output
        .iter()
        .any(|item| matches!(item, OutputItem::ToolCall { .. }))
    {
        return Err("tool call in summary reply");
    }
    if response.is_truncated(max_output_tokens) {
        return Err("summary reply truncated at output limit");
    }
    let text = extract_text(response).unwrap_or_default();
    if text.trim().is_empty() {
        return Err("empty summary text");
    }
    if contains_tool_markup(&text) {
        return Err("tool markup in summary text");
    }
    Ok(text)
}
