//! Fold state for one streaming turn: the running assistant text, reasoning
//! chunks, tool calls, usage, and the provider's finish_reason, accumulated
//! as the stream's deltas land. The drive loop folds events into this state
//! and builds the authoritative CompletionResponse from it once the stream
//! ends. Split from call.rs so the fold state stays a self-contained concern
//! separate from the turn-driving orchestration.

use std::collections::HashSet;

use houyicoder_protocol::llm::{CompletionResponse, OutputItem, Usage};
use houyicoder_protocol::tool::unique_model_call_id;

/// A malformed tool call kept so a normal finish can report the parse failure
/// back to the model without writing an illegal tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MalformedCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) error: String,
}

/// The whole reply a turn opened by background endings gives when it has
/// nothing the user needs to hear. The runtime recognizes it only on the first
/// call of such a turn; anywhere else it is ordinary text.
pub(crate) const SILENT_REPLY: &str = "<silent/>";

/// The most held output before it is released regardless. A reply this long
/// is not a silent one, and holding it longer would only delay what the user
/// is about to read.
const HOLDBACK_LIMIT: usize = 64 * 1024;

/// One streamed fragment kept back while a call may still end silently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeldDelta {
    Text(String),
    Reasoning(String),
}

/// The fragments a possibly-silent call has produced, in arrival order.
#[derive(Default, Clone)]
pub(crate) struct Holdback {
    deltas: Vec<HeldDelta>,
    bytes: usize,
}

/// The accumulator the drive loop folds streaming events into. The fields are
/// pub(crate) so call.rs's fold_event mutates them inline as deltas land; the
/// response is built once at stream end via into_response. finish_reason drives
/// the recovery decision ("length" = cut at the output cap → resume-direct
/// nudge before surfacing a truncation notice).
#[derive(Default, Clone)]
pub(crate) struct StreamFold {
    pub(crate) assistant_text: String,
    pub(crate) reasoning: Vec<String>,
    pub(crate) tool_calls: Vec<OutputItem>,
    /// Malformed tool calls the provider stream reported. They are never
    /// executable output, kept only to report the parse failure to the model.
    pub(crate) malformed_calls: Vec<MalformedCall>,
    pub(crate) usage: Usage,
    /// The provider's finish_reason for the stream (stop / length / ...).
    pub(crate) finish_reason: Option<String>,
    /// Present while the call may still end silently. Its fragments have not
    /// reached the frontend or the log; they are released in order the moment
    /// the call shows it has something to say.
    holdback: Option<Holdback>,
}

impl StreamFold {
    /// A fold for one call, holding its output back when the call is allowed
    /// to end silently.
    pub(crate) fn holding(silent_window: bool) -> Self {
        Self {
            holdback: silent_window.then(Holdback::default),
            ..Self::default()
        }
    }

    /// Whether output is still being held back.
    pub(crate) fn is_holding(&self) -> bool {
        self.holdback.is_some()
    }

    /// Keep one fragment back. Returns true when the call can no longer end
    /// silently, so the caller releases everything held: the text left the
    /// silent reply's prefix, or the held output outgrew what a silent reply
    /// could be.
    pub(crate) fn hold(&mut self, delta: HeldDelta) -> bool {
        let Some(held) = self.holdback.as_mut() else {
            return false;
        };
        held.bytes += match &delta {
            HeldDelta::Text(text) | HeldDelta::Reasoning(text) => text.len(),
        };
        held.deltas.push(delta);
        held.bytes > HOLDBACK_LIMIT || !SILENT_REPLY.starts_with(self.assistant_text.trim())
    }

    /// Stop holding and hand back what was held, oldest first.
    pub(crate) fn take_held(&mut self) -> Vec<HeldDelta> {
        self.holdback
            .take()
            .map(|held| held.deltas)
            .unwrap_or_default()
    }

    /// Whether the finished call ended silently: it held its output to the
    /// end, called no tool, and its whole text is the silent reply.
    pub(crate) fn ended_silently(&self) -> bool {
        self.is_holding()
            && self.tool_calls.is_empty()
            && self.assistant_text.trim() == SILENT_REPLY
    }

    /// Build the authoritative CompletionResponse from the folded state. The
    /// loop appends it (deltas + this AssistantMessage + ToolCalls) to the log.
    pub(crate) fn into_response(self, model: String) -> CompletionResponse {
        let mut output: Vec<OutputItem> = Vec::new();
        // Join the per-delta reasoning chunks into ONE Reasoning output item.
        // The fold pushes each ReasoningDelta's text onto state.reasoning; if
        // we mapped each element to its own OutputItem the transcript would
        // render one thinking row per delta (a word-chunked wall of rows).
        if !self.reasoning.is_empty() {
            output.push(OutputItem::Reasoning {
                text: self.reasoning.join(""),
            });
        }
        if !self.assistant_text.is_empty() {
            output.push(OutputItem::Text {
                text: self.assistant_text,
            });
        }
        // The provider picks call ids, and the user shell shape is reserved:
        // a model call that spells it would be read as a command the user
        // typed. Normalizing here covers every model response, because every
        // one passes through this fold before the call is appended. The ids
        // are also kept distinct within the response: renaming one can land
        // on a sibling the provider sent, and two calls sharing an id would
        // route a result to the wrong one.
        let mut taken = HashSet::new();
        output.extend(self.tool_calls.into_iter().map(|item| match item {
            OutputItem::ToolCall { id, name, input } => OutputItem::ToolCall {
                id: unique_model_call_id(&id, &mut taken),
                name,
                input,
            },
            other => other,
        }));
        CompletionResponse {
            output,
            usage: self.usage,
            model,
            finish_reason: self.finish_reason,
        }
    }
}

#[cfg(test)]
mod tests;
