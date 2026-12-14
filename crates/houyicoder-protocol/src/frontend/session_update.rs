//! ACP session/update wire type — the turn-level event stream the service
//! pushes to the client. A serde wire type matching the official
//! agent-client-protocol SessionUpdate shape (internally tagged by
//! sessionUpdate, camelCase fields, snake_case enum variants) so the
//! cross-decode fixture in service/tests/ gates fidelity against that
//! crate. The protocol layer owns these wire types; the engine SessionLogEntry
//! maps to them at the service boundary, so the frontend renders the full
//! turn stream without importing engine types.
//!
//! Only the standard variants the current server emits are typed here
//! (UserMessageChunk, AgentMessageChunk, AgentThoughtChunk, ToolCall,
//! ToolCallUpdate). The remaining ACP variants (Plan, AvailableCommandsUpdate,
//! CurrentModeUpdate, ConfigOptionUpdate, SessionInfoUpdate) land when the
//! ACP adapter phase emits them; a standard client ignores an unknown
//! sessionUpdate variant.
//!
//! Optional fields the server does not emit, such as annotations and uri, are
//! omitted because serde ignores unknown fields on decode. The one _meta we
//! emit is a tool-call duration under the acpx namespace of a ToolCallUpdate.
//! Kinds with no base-protocol counterpart, such as CompactionBoundary and
//! Summary, do NOT ride session/update. They ride the acpx/context/* extension
//! notifications in crate::acpx. The two streams are orthogonal, because
//! session/update is the ACP-standard turn stream and acpx/context/* is the
//! durable-context audit stream.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::run::ContentBlock;
use crate::acp_wire::Meta;
use std::fmt::Display;
use std::fmt::Formatter;

/// One chunk of streaming content (ACP ContentChunk). The full type adds
/// an unstable message_id; omitted here, decode parity holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentChunk {
    pub content: ContentBlock,
}

impl ContentChunk {
    pub fn new(content: ContentBlock) -> Self {
        Self { content }
    }
}

/// Unique identifier for a tool call within a session (ACP ToolCallId). A
/// transparent newtype over a string so the wire shape is an unadorned
/// string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolCallId(pub String);

impl ToolCallId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

impl From<String> for ToolCallId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for ToolCallId {
    fn from(s: &str) -> Self {
        Self(s.into())
    }
}

impl Display for ToolCallId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The category of a tool call (ACP ToolKind). snake_case on the wire; Other
/// is the default a server emits when the tool does not fit a listed
/// category. The wire field name is kind because ACP defines it on the
/// ToolCall struct — that is an ACP-owned field, not our discriminator tag,
/// so cross-decode fidelity requires keeping it. non_exhaustive so a new
/// category lands without reworking every match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    #[default]
    #[serde(other)]
    Other,
}

/// Execution status of a tool call (ACP ToolCallStatus). snake_case on the
/// wire; Pending is the default before the call runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCallStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// A file location a tool call touches (ACP ToolCallLocation). camelCase on
/// the wire; the optional line number and _meta the server does not emit are
/// omitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallLocation {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

impl ToolCallLocation {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            line: None,
        }
    }
}

/// Content produced by a tool call (ACP ToolCallContent). Internally tagged
/// by type. The Content variant wraps a standard content block. The Diff
/// variant carries a file change the client renders inline and, in an editor
/// with a review panel, adds to its change list. The Terminal variant is
/// not emitted here, since a command stays behind the host fence rather than
/// the client's terminal.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum ToolCallContent {
    Content {
        content: ContentBlock,
    },
    Diff {
        path: String,
        /// The file's text before the change. None for a new file, which lets
        /// the client render the whole file as added.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_text: Option<String>,
        new_text: String,
    },
}

/// A tool call the model requested (ACP ToolCall). camelCase fields. The
/// server emits the fields the engine ToolCall event carries (tool_call_id,
/// title, kind, status, raw_input); content, locations, and raw_output are
/// optional and default empty when the engine did not produce them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub tool_call_id: ToolCallId,
    pub title: String,
    /// The raw tool name the model invoked, such as bash, edit, or agent,
    /// carried beside the human title so a client that keys on the tool
    /// identity can render its own icon or route. Omitted when the call has no
    /// stable name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "ToolKind::is_other")]
    pub kind: ToolKind,
    #[serde(default, skip_serializing_if = "ToolCallStatus::is_pending")]
    pub status: ToolCallStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolCallContent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<ToolCallLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Value>,
}

impl ToolCall {
    pub fn new(tool_call_id: impl Into<ToolCallId>, title: impl Into<String>) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            title: title.into(),
            name: None,
            kind: ToolKind::Other,
            status: ToolCallStatus::Pending,
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
        }
    }

    /// The raw tool name the model invoked, so a client keys on the identity
    /// rather than only the display title.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn raw_input(mut self, input: Value) -> Self {
        self.raw_input = Some(input);
        self
    }

    pub fn raw_output(mut self, output: Value) -> Self {
        self.raw_output = Some(output);
        self
    }

    pub fn status(mut self, status: ToolCallStatus) -> Self {
        self.status = status;
        self
    }

    /// The category a client renders the call under.
    pub fn kind(mut self, kind: ToolKind) -> Self {
        self.kind = kind;
        self
    }

    /// The files the call touches, so a client can offer a jump to them.
    pub fn locations(mut self, locations: Vec<ToolCallLocation>) -> Self {
        self.locations = locations;
        self
    }
}

impl ToolKind {
    fn is_other(&self) -> bool {
        matches!(self, ToolKind::Other)
    }
}

impl ToolCallStatus {
    fn is_pending(&self) -> bool {
        matches!(self, ToolCallStatus::Pending)
    }
}

/// The optional fields a ToolCallUpdate carries (ACP ToolCallUpdateFields).
/// Flattened into the surrounding ToolCallUpdate so the wire shape is the
/// fields inlined, matching the wire flatten. All optional; only the
/// fields the server updates are set.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallUpdateFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ToolCallStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ToolKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<ToolCallLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Value>,
    /// Content the update adds to the call, such as the output lines a
    /// running command has printed so far.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolCallContent>,
}

impl ToolCallUpdateFields {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn status(mut self, status: ToolCallStatus) -> Self {
        self.status = Some(status);
        self
    }

    /// The human title a card renders for the call under review.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// The category a client renders the call under.
    pub fn kind(mut self, kind: ToolKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// The files the call touches, so a client can offer a jump to them.
    pub fn locations(mut self, locations: Vec<ToolCallLocation>) -> Self {
        self.locations = locations;
        self
    }

    pub fn raw_output(mut self, output: Value) -> Self {
        self.raw_output = Some(output);
        self
    }

    /// Content the update adds to the call, such as partial output.
    pub fn content(mut self, content: Vec<ToolCallContent>) -> Self {
        self.content = content;
        self
    }
}

/// An update to a tool call's status or results (ACP ToolCallUpdate). The
/// fields are flattened in so the wire shape is tool_call_id plus the
/// updated fields inlined, matching the wire flatten. Extension data such as
/// the call's measured duration rides _meta rather than the field root, so a
/// strict client that validates the field set is not tripped by a nonstandard
/// key.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallUpdate {
    pub tool_call_id: ToolCallId,
    #[serde(flatten)]
    pub fields: ToolCallUpdateFields,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

impl ToolCallUpdate {
    pub fn new(tool_call_id: impl Into<ToolCallId>, fields: ToolCallUpdateFields) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            fields,
            meta: None,
        }
    }

    /// Attach the measured wall-clock duration of the call this update
    /// answers, in milliseconds, under the acpx namespace of _meta. Set on
    /// the completion update so a client shows how long the call took. The
    /// value lives in _meta so the standard field set stays untouched.
    pub fn duration_ms(mut self, duration_ms: u64) -> Self {
        let meta = self.meta.get_or_insert_with(Meta::new);
        // A pre-existing non-object acpx entry would swallow the duration, so
        // replace it with an object rather than trusting whatever is there.
        let entry = meta
            .entry("acpx".to_string())
            .or_insert_with(|| Value::Object(Meta::new()));
        if !entry.is_object() {
            *entry = Value::Object(Meta::new());
        }
        if let Value::Object(map) = entry {
            map.insert("durationMs".to_string(), Value::from(duration_ms));
        }
        self
    }

    /// The measured duration in milliseconds recorded on this update, if any.
    pub fn recorded_duration_ms(&self) -> Option<u64> {
        self.meta.as_ref()?.get("acpx")?.get("durationMs")?.as_u64()
    }
}

/// One ACP session/update notification, wire form. Internally tagged by
/// sessionUpdate with snake_case variant names, matching the
/// SessionUpdate enum so the cross-decode fixture gates fidelity. The
/// variants cover the session-update kinds the server emits or accepts; a
/// future variant lands without reworking every match (non_exhaustive).
///
/// - UserMessageChunk: a chunk of the user's message.
/// - AgentMessageChunk: a chunk of the agent's reply.
/// - AgentThoughtChunk: a chunk of the agent's reasoning.
/// - ToolCall: a new tool call was initiated.
/// - ToolCallUpdate: a tool call's status or results updated.
/// - UsageUpdate: context window usage (tokens used / window size).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SessionUpdate {
    UserMessageChunk(ContentChunk),
    AgentMessageChunk(ContentChunk),
    AgentThoughtChunk(ContentChunk),
    ToolCall(ToolCall),
    ToolCallUpdate(ToolCallUpdate),
    /// A plan the agent posted (entries with priority + status).
    Plan(Plan),
    /// The set of slash commands the agent advertises (for palette UI).
    AvailableCommandsUpdate(AvailableCommandsUpdate),
    /// The active session mode changed (e.g. plan/default/acceptEdits).
    CurrentModeUpdate(CurrentModeUpdate),
    /// A session config option changed (e.g. model, sandbox).
    ConfigOptionUpdate(ConfigOptionUpdate),
    /// Session metadata (title, updated_at) changed. Uses MaybeUndefined so
    /// a null field clears the value, an absent field leaves it unchanged.
    SessionInfoUpdate(SessionInfoUpdate),
    /// Context window usage report (tokens in use vs window size).
    UsageUpdate(UsageUpdate),
    /// A delegating tool call started a child agent, announced so a client can
    /// offer the child as its own thread. Only sent to a client that declared
    /// subagents support.
    SubagentUpdate(SubagentUpdate),
}

/// The announcement that a delegating tool call started a child agent. A client
/// that declared subagents support turns this into a thread keyed by the child
/// session id; a client that did not is never sent this update.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubagentUpdate {
    /// The child agent's own session id, the key for its thread.
    pub session_id: String,
    /// The role and job, for the thread title.
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The parent tool call the child was delegated from.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent_call: String,
}

/// A plan entry: a content line, a priority, and a status.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanEntryPriority,
    pub status: PlanEntryStatus,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryPriority {
    High,
    Medium,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanEntryStatus {
    Pending,
    InProgress,
    Completed,
}

/// A plan the agent posts: a list of entries.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    #[serde(default)]
    pub entries: Vec<PlanEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// An available slash command the agent advertises.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<AvailableCommandInput>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// Unstructured command input (a hint string).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableCommandInput {
    pub hint: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// The set of available commands.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableCommandsUpdate {
    #[serde(default)]
    pub available_commands: Vec<AvailableCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// A mode change (the active session mode id).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentModeUpdate {
    pub current_mode_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// A config-option change (opaque first-cut: the option id + value).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigOptionUpdate {
    #[serde(default)]
    pub config_options: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// Session metadata change. title/updated_at use MaybeUndefined so null
/// clears and absent leaves unchanged.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfoUpdate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// Context window usage: tokens in use vs total window size. The monetary
/// cost some peers attach is deliberately not modeled — usage reporting
/// stays token-based. A peer-emitted cost field is ignored on decode.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageUpdate {
    pub used: u64,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

#[cfg(test)]
mod tests;
