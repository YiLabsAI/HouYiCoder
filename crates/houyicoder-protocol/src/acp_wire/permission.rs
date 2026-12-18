//! The reverse permission ask: mid-turn, a tool needs a human verdict before
//! the run proceeds. The adapter sends a RequestPermissionRequest carrying
//! the call under review and the options the client may return; the client
//! picks one (allow once / always, reject once / always) or the ask is
//! cancelled. A session/cancel reaps a pending ask to Cancelled rather than
//! leaving a dangling JSON-RPC id.

use serde::{Deserialize, Serialize};

use super::Meta;
use crate::frontend::run::ApprovalScope;
use crate::frontend::session_update::ToolCallUpdate;

/// The label of the option that approves this one call.
pub const APPROVAL_YES_LABEL: &str = "Yes";

/// The label of the option that refuses this one call.
pub const APPROVAL_NO_LABEL: &str = "No";

/// The lifetime suffix a remember label carries for the given scope. A
/// once scope installs nothing durable, so it has no suffix. The table lives
/// here so the label and the card's clipping tail read the same words.
pub fn remember_lifetime_suffix(scope: ApprovalScope) -> Option<&'static str> {
    match scope {
        ApprovalScope::Session => Some(" (this session)"),
        ApprovalScope::Workspace => Some(" (this workspace)"),
        ApprovalScope::Once => None,
    }
}

/// The label of the option that approves and remembers this call, naming the
/// target it authorizes and the lifetime the grant lasts. The lifetime suffix
/// stays at the end so the card can keep it visible when the row clips. A
/// once scope carries no lifetime and is not a remember grant, so it returns
/// the plain yes label.
pub fn format_remember_label(target: &str, scope: ApprovalScope) -> String {
    let Some(suffix) = remember_lifetime_suffix(scope) else {
        return APPROVAL_YES_LABEL.to_string();
    };
    format!("Yes, and don't ask again for {target}{suffix}")
}

/// The kind of a permission option a client may pick: allow/reject, once or
/// always. The agent presents the set; the client picks one (or the ask is
/// cancelled). snake_case on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

/// One option the agent offers the client on a permission ask. The client
/// selects one (allow once / always, reject once / always) or the ask is
/// cancelled.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
    /// The lifetime choosing this option installs, when it installs one. Once
    /// and reject options carry none, and an option produced by a peer that
    /// predates this field decodes as none, so a client never reads a lifetime
    /// out of the label text. Additive: a peer that does not know the field
    /// ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ApprovalScope>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// The selected-permission outcome: the option id the client picked. Carried
/// inside the RequestPermissionOutcome Selected variant; camelCase fields so
/// optionId matches the wire shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectedPermissionOutcome {
    pub option_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// The three-state outcome of a permission ask. Cancelled is the third
/// state (no payload): the run was cancelled (a session/cancel reaped the
/// pending ask, per the control-lease spec) rather than answered
/// allow/reject. Tagged by an inner outcome field, so the response nests two
/// outcome levels: the outer ResponsePermissionResponse field name, the
/// inner enum discriminator.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RequestPermissionOutcome {
    /// The ask was cancelled (the pending reverse request was reaped, not
    /// answered). No payload.
    Cancelled,
    /// The client selected one of the offered options.
    Selected(SelectedPermissionOutcome),
}

/// A reverse permission request the adapter sends to the client mid-turn: a
/// tool needs a human verdict before the run proceeds. The tool_call carries
/// the call under review (a ToolCallUpdate, not a full ToolCall); the options
/// are the verdicts the client may return. req_id closure on cancel is
/// enforced at the adapter: a session/cancel resolves this ask to Cancelled
/// rather than leaving a pending JSON-RPC id dangling.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPermissionRequest {
    pub session_id: String,
    pub tool_call: ToolCallUpdate,
    #[serde(default)]
    pub options: Vec<PermissionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

/// The response to a reverse permission request. The outcome nests one level
/// (the outer field is outcome, the inner enum is also tagged by outcome),
/// matching the base protocol's double-outcome shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPermissionResponse {
    pub outcome: RequestPermissionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}
