//! Assembling the request one model call sends.

use houyicoder_context::{CheckpointManifest, SessionLogEntry};
use houyicoder_protocol::llm::{CompletionRequest, ModelSettings};

use crate::agent::RequestInferenceConfig;
use crate::agent::Runner;
use crate::agent::context::AssembledContext;
use crate::agent::model_window::normalize_model_for_api;

/// The output cap a normal step asks for. It leaves room for a long
/// multi-file reply while staying well below a large model's ceiling, so the
/// near-cap detector, which compares measured output to this value, still fires
/// on a real cut rather than sitting hundreds of thousands of tokens away from
/// any reply.
const WORKING_OUTPUT_CAP: u32 = 32_768;

/// The output cap a step retried from a length cut escalates to. It is roughly
/// twice the working cap, so a reply that genuinely needed more room gets one,
/// yet it stays far below a large model's ceiling.
const ESCALATED_OUTPUT_CAP: u32 = 64_000;

/// The output cap one request asks for, from the model's resolved ceiling, the
/// window it runs in, the input already counted, and whether this step retries
/// a length cut.
///
/// A normal step asks for the working cap, not the model's full ceiling. That
/// working value is also the near-cap detector's threshold, so asking for the
/// ceiling on every step would push the detector out of reach of any real
/// reply. A step retried from a length cut asks for the escalated cap, but
/// never beyond what the model supports or what the window can still hold
/// after the input and a safety margin, so the request never exceeds the
/// window on either side. The small positive floor keeps a window already past
/// its limit from asking the provider for nothing.
pub(in crate::agent) fn request_output_cap(
    resolved: u32,
    window: u32,
    input_tokens: u32,
    escalated: bool,
) -> u32 {
    const WINDOW_SAFETY_MARGIN: u32 = 2_000;
    let target = if escalated {
        resolved.min(ESCALATED_OUTPUT_CAP)
    } else {
        resolved.min(WORKING_OUTPUT_CAP)
    };
    // A zero window means the window is unknown, so the request's cap is the
    // only bound and the target stands.
    if window == 0 {
        return target;
    }
    // Leave room for the input and a margin so input plus this cap fits the
    // window. A tiny window still yields a small positive cap rather than zero.
    let room = window
        .saturating_sub(input_tokens)
        .saturating_sub(WINDOW_SAFETY_MARGIN);
    target.min(room).max(1)
}

impl Runner {
    /// Build the request this turn sends: the instructions with the dynamic
    /// suffix, the assembled messages and their boundary, the tools, and the
    /// cache declarations. The endpoint's cache convention is resolved here
    /// because the provider holds no resolver, and a model that declares none
    /// keeps the request default.
    pub(in crate::agent) fn build_request(
        &self,
        model: &str,
        assembled: AssembledContext,
        settings: ModelSettings,
    ) -> CompletionRequest {
        let mut request = CompletionRequest {
            model: normalize_model_for_api(model),
            instructions: assemble_instructions(&assembled.system, &self.config.instructions),
            // The configured instructions append after the dynamic suffix, so
            // the offset into the assembled system is still where the suffix
            // begins in the final string.
            dynamic_boundary: Some(assembled.dynamic_boundary),
            input: assembled.messages,
            tools: self.tools.tool_defs(),
            settings,
            cache_breakpoints: Vec::new(),
            cache_format: self
                .catalog_resolver
                .as_deref()
                .and_then(|r| r.catalog_cache_format(model))
                .unwrap_or_default(),
        };
        // The policy decides which cache positions exist; the provider lowers
        // each breakpoint to the form the endpoint declared.
        let policy = self.cache_policy.policy();
        self.cache_policy
            .apply(&mut request.cache_breakpoints, &policy);
        request
    }

    /// Assemble the request prefix for the shared-prefix summary path. It
    /// reads the same events, prompt, tools, and model window as the turn
    /// request but never advances or records prefix state.
    pub(in crate::agent) fn assemble_summary_request(
        &self,
        inference: RequestInferenceConfig,
        events: &[SessionLogEntry],
        manifest: Option<&CheckpointManifest>,
    ) -> (RequestInferenceConfig, AssembledContext) {
        let parts = self.assembly_parts();
        self.context_builder.set_model_reasoning(&inference.model);
        let assembled = self.context_builder.build_for_summary(
            events,
            manifest,
            Some(self.store.backend()),
            &parts.input(),
        );
        (inference, assembled)
    }
}

/// Append configured instructions to the assembled system prompt. An empty
/// configured field returns the assembled system verbatim. Appending keeps
/// the static identity/framework prefix byte-stable for prompt-cache.
fn assemble_instructions(assembled_system: &str, configured: &str) -> String {
    if configured.is_empty() {
        assembled_system.to_string()
    } else {
        format!("{assembled_system}\n\n{configured}")
    }
}

#[cfg(test)]
mod tests;
