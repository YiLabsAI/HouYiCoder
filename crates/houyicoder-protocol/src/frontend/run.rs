//! Wire shapes for a run outcome and the approval handshake. The engine's
//! RunResult / RunOutcome / RunError are Debug-only types carrying complex
//! provider, context, and verify-failure payloads; they do not cross the
//! wire directly. The service maps them to these serde shapes at the
//! boundary; the client deserializes them so the frontend branches on the
//! same outcome shape the engine produced, without depending on engine
//! types.

use crate::acp_wire::PermissionOption;
use crate::frontend::permission::AskReason;
use crate::llm::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The reason a run stopped, wire form. A closed string enum matching the
/// base agent protocol prompt stop_reason field so a standard client can
/// decode every value a peer emits (the cross-decode fixture gates this).
/// The service emits only EndTurn / Cancelled / MaxTurnRequests today;
/// MaxTokens and Refusal are kept for cross-decode parity and are not
/// emitted yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
}

/// One content block of a multimodal message, wire form. Internally tagged
/// by type to match the base agent protocol content block shape
/// ({"type":"text","text":"..."}) so the cross-decode fixture passes. Text
/// carries the string; Image carries base64 data plus its mime type (not a
/// URL + alt text). The mime_type field renames to mimeType on the wire to
/// match the base agent protocol content block (camelCase); the enum-level
/// snake_case applies to variant tags (text / image / resource_link /
/// resource), and the field renames override it for the camelCase fields.
/// non_exhaustive so an Audio or future block lands without reworking
/// every match.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    /// A referenced resource a client attached (an IDE @file, a linked
    /// document). The server inlines a local text file under the read rules
    /// and refuses any other scheme by name.
    ResourceLink {
        uri: String,
        #[serde(default)]
        name: Option<String>,
    },
    /// Text the client embedded in the prompt rather than pointing at. The
    /// server frames it as untrusted material under the same token cap; a
    /// block with no text body is refused by name.
    Resource {
        resource: EmbeddedResource,
    },
}

/// The contents of an embedded resource: its origin uri plus either text or
/// a base64 blob, matching the base protocol resource block. When a block
/// carries both, the text is the body and the blob is not read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddedResource {
    /// The uri the client attributes the content to. It is a label on the
    /// wire, not a path the server reopens.
    pub uri: String,
    /// The text body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The base64 body of a binary resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
    /// The media type of the body.
    #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// A wire approval request: the tool call id, the tool name, and the input
/// the model passed. The ToolCall event is already in the session
/// log; approval decides whether resume executes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub call_id: String,
    pub tool_name: String,
    pub input: Value,
    /// The verdict options the server offers (N-option: the card renders
    /// these dynamically, not a hardcoded set). Empty when the server
    /// defers the option set to the client; the client uses its default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<PermissionOption>,
    /// Why the engine is asking. None when an older engine that does not
    /// attach a reason sent the request — the card renders a generic prompt.
    /// Default + skip-when-none keep the field backward compatible both ways:
    /// an old client ignores it, an old server omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AskReason>,
    /// The child delegation this ask was routed up from over the bus, when
    /// the ask originates from a spawned child rather than the parent's own
    /// run. None for a parent tool call. The card labels the child type so a
    /// user can tell a child's ask from the parent's when several delegations
    /// are in flight. Default + skip-when-none keep the field backward
    /// compatible both ways.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationSource>,
}

/// The origin of a permission ask routed up from a spawned child: the child
/// session id and its agent type, so the approval card can label which
/// delegation the ask belongs to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegationSource {
    pub child_id: String,
    pub subagent_type: String,
}

/// How long an approval lasts, which is also how long the server keeps a grant
/// it remembers for that approval. Once covers the frozen call the card
/// described and nothing after it; Session lasts until the session ends, so a
/// restart forgets it; Workspace lasts for this workspace on this machine and
/// is restored on the next start while it still names the same directory. A
/// spelling this build does not know fails to decode rather than widening to a
/// longer lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    #[default]
    Once,
    Session,
    Workspace,
}

impl ApprovalScope {
    /// The wire spelling, also the label the durable decision record stores.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Session => "session",
            Self::Workspace => "workspace",
        }
    }
}

/// A caller decision on one approval. A rejected call gets a rejected-by-user
/// tool result so the model sees the veto; updated_input carries an answer-
/// populated input the human-in-the-loop UI injected (None for a plain
/// approve or reject). scope is the lifetime the client chose. The server
/// reduces it against what the ask can keep, installs the grant at that
/// lifetime, and records the kept lifetime on the durable PermissionDecision
/// audit event, because the verdict trail would otherwise be lost over the
/// wire (the engine ApprovalDecision carries no scope — it is consumed at the
/// boundary).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalDecision {
    pub call_id: String,
    pub approved: bool,
    pub updated_input: Option<Value>,
    #[serde(default)]
    pub scope: ApprovalScope,
    /// Whether the verdict came from the glance countdown rather than a human
    /// press. False when an older client omits it, so the audit reads a missing
    /// flag as a human answer rather than guessing auto.
    #[serde(default)]
    pub auto: bool,
}

/// How a run ended, wire form. The engine RunOutcome carries a VerifyFailure
/// and an AgentId; here VerifyFailed carries a summary string the frontend
/// surfaces, and Handoff carries the agent id as a string. Tagged so the
/// frontend matches one arm per outcome, matching the engine enum.
///
/// Interruption is not a wire outcome: a tool needing approval is surfaced
/// mid-turn as a server-to-client reverse request (ServerRequestEnvelope with
/// a Permission payload); the run does not end. The service drives the
/// suspend-return + reverse-request + resume loop; the wire only carries the
/// final outcome when the run actually ends.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RunOutcome {
    /// The model produced a final answer, as one or more content blocks.
    FinalOutput { content: Vec<ContentBlock> },
    /// The turn handed off to another agent; the caller spawns it.
    Handoff { agent: String },
    /// An external abort cancelled an in-flight run. The string carries the
    /// reason.
    Interrupted { reason: String },
    /// FinalOutput reached but the verify gate rejected it. The string is the
    /// finding summary the frontend surfaces before re-prompting the model.
    VerifyFailed { summary: String },
    /// The run hit the max_turns backstop. The model did not produce a final
    /// answer; the caller can resume to continue. Carries is_error semantics
    /// (a graceful result, not a crash) — the turns + usage still travel the
    /// RunResult so the frontend shows cost statistics.
    MaxTurnsReached { turns: u32 },
}

/// A run result, wire form. Carries the outcome, the turn count, the token
/// usage, and the stop reason mapped from the engine outcome at the service
/// boundary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResult {
    pub outcome: RunOutcome,
    pub turns: u32,
    pub usage: Usage,
    pub stop_reason: StopReason,
}

/// A run failure, wire form. The engine RunError carries ContextError and
/// ProviderError; here it is the category plus the Display string the
/// frontend records as an error line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunError {
    pub category: String,
    pub message: String,
}

#[cfg(test)]
mod tests;
