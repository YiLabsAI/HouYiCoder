//! The wire form of the permission mode and the durable rule set, returned to
//! the frontend over the wire so the TUI renders /mode and /rules without
//! importing the permission crate. The engine types live in the permission
//! crate (a mode enum, a rule struct with an effect and an optional content
//! pattern); the wire form mirrors the shape but owns no behavior, so the
//! service boundary maps the engine state to this wire type and the TUI
//! renders it directly. The effect is narrowed to the two durable verdicts the
//! rule surface manages: allow and reject. An interactive ask is a transient
//! verdict, not a stored rule, so it has no wire variant here.

use serde::{Deserialize, Serialize};

/// The agent permission mode, wire form. Two modes — Manual asks before any
/// call it cannot prove read-only and non-destructive; Auto allows operations
/// the side-effect table classifies as exec or filesystem and asks before
/// network, a call the tool declares it must approve, and a destructive call
/// whose name the table leaves unclassified (the default). The service
/// boundary translates the engine mode to this wire form on /mode; the TUI
/// renders the label without pulling in the permission crate. Marked
/// non_exhaustive so a future variant fails safe rather than a match error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PermissionMode {
    /// Ask unless the call is read-only and non-destructive.
    Manual,
    /// Allow classified exec and filesystem; ask network, native approval,
    /// and an unclassified destructive call. The default.
    Auto,
}

/// The effect a stored rule assigns to a matched tool action, wire form.
/// Three verdicts mirror the engine Effect: allow, reject (deny), and ask
/// (always prompt). Ask rules are session-scoped (kept in memory, not
/// persisted to disk) but they ARE stored rules the gate consults, so the
/// wire carries the variant — /rules shows them and the mapping round-trips
/// them losslessly. snake_case on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionEffect {
    Allow,
    Reject,
    Ask,
}

/// The default effect for a rule constructed without one: allow (the most
/// common durable verdict an interactive always-allow lands).
impl Default for PermissionEffect {
    fn default() -> Self {
        Self::Allow
    }
}

/// The prompt level an ask rule requests, wire form. Only the two prompt
/// levels are selectable; a rule that wants silence sets the allow effect.
/// Absent on the rule means confirm (the safe default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionAskTier {
    #[serde(alias = "glance", alias = "Glance")]
    Countdown,
    Confirm,
}

/// A content pattern matched against the tool input string, wire form. The
/// three tiers mirror the engine rule shape: exact (literal full-string
/// match), prefix (input starts with this string), and glob (a case-insensitive
/// glob pattern). None means the rule matches the tool regardless of input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PermissionRuleContent {
    Exact { value: String },
    Prefix { value: String },
    Glob { value: String },
}

/// Where a rule lives: user (shared across projects, in the home dir),
/// project (checked into the repo), local (a runtime temp, not committed),
/// session (in-memory, cleared on restart — a "don't ask again this session"
/// consent), or builtin (shipped with the binary, seeded at construction, the
/// user can disable but not edit). Mirrors the engine rule's scope; the wire
/// form lets the /permissions view render every rule without importing the
/// permission crate. snake_case on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleDestination {
    User,
    Project,
    Local,
    Session,
    Builtin,
}

impl RuleDestination {
    /// The default destination for a rule added without an explicit pick:
    /// project (repo-shared, the most common interactive always-allow target).
    pub const DEFAULT: Self = Self::Project;
}

impl Default for RuleDestination {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A durable permission rule, wire form. Pairs a tool name (action) with an
/// optional content pattern, an effect, and the destination (persistence
/// scope) the rule lands in. The service boundary maps the engine rule to
/// this wire form on /rules; the TUI renders the list without importing the
/// permission crate. content is None for a tool-level rule that matches
/// regardless of input. destination defaults to project so a legacy add that
/// omits it round-trips losslessly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRule {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<PermissionRuleContent>,
    pub effect: PermissionEffect,
    /// The prompt level an ask rule requests. Absent means confirm (the safe
    /// default), so a rule written before tiers existed keeps a hard ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<PermissionAskTier>,
    #[serde(default)]
    pub destination: RuleDestination,
}

/// One entry in the session verdict log, wire form. The server emits each
/// permission decision as an acpx/context/permission_decision notification
/// whose params carry the tool, the verdict (allow / deny), the scope, and the
/// call_id. This struct is the typed deserialization target for those params
/// the TUI accumulates verdicts from the live acpx stream into a typed log
/// (not stringly-typed JSON poking), so the /permission verdict-log render is
/// type-checked. The verdict is the durable label the engine verdict renders
/// to (allow / deny), not the transient Ask state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionDecisionEntry {
    /// The tool the decision was for (e.g. "bash").
    pub tool: String,
    /// The durable verdict label the engine verdict renders to ("allow" /
    /// "deny"). A string, not an enum, because the server emits the engine
    /// verdict's own label and the TUI renders it verbatim.
    pub verdict: String,
    /// The lifetime the approval covered: once, session, or workspace.
    pub scope: String,
    /// The tool-call id the decision attached to, linking back to the
    /// trajectory tool_call row.
    pub call_id: String,
}

/// Why an approval prompt is being shown, wire form. Mirrors the engine
/// AskReason so the approval card can render a one-sentence explanation
/// without importing the permission crate. The source drives the wording and
/// which options the card offers (a system-safety ask hides the
/// remember-this-choice option). Marked non_exhaustive so a future source
/// fails safe rather than a match error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AskSource {
    /// An ask rule the user configured, including rules shipped as builtin
    /// defaults.
    UserRule,
    /// A protected path the agent must never write to silently.
    SystemSafety,
    /// A deterministic heuristic that flagged the call as risky.
    Detection,
    /// The tool itself declared that it needs approval.
    ToolNative,
    /// An unknown source from a newer engine. A legacy frontend renders a
    /// generic prompt instead of failing to deserialize.
    #[serde(other)]
    Unknown,
}

/// Why a call was rejected without asking, wire form. Carries the source so
/// the frontend can tell a user-configured deny from a headless fallback and
/// from a write the fence would refuse anyway. Marked non_exhaustive so a
/// future source fails safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DenySource {
    /// A deny rule the user configured.
    UserRule,
    /// Headless operation turned an approval prompt into a rejection because
    /// there is no one to answer it.
    Headless,
    /// The execution fence refuses the write, so an approval would only
    /// produce a refusal after the user said yes.
    Fence,
    /// A source from a newer engine. A legacy frontend still reads the
    /// rejection and shows the detail instead of failing to deserialize.
    #[serde(other)]
    Unknown,
}

/// The autonomy level of a verdict, wire form: silent runs at once, countdown
/// prompts and auto-approves after the countdown, confirm prompts and always
/// waits for a human.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskTier {
    Silent,
    #[serde(alias = "glance", alias = "Glance")]
    Countdown,
    Confirm,
}

/// Why a call was escalated to the user, wire form. The validator name is a
/// stable identifier the frontend uses as a metrics bucket key; detail is the
/// one sentence the user reads; containment_note is an optional dim line the
/// fence contributes when it is expected to reject a call the user is about to
/// approve (purely informational — the gate never turns it into a rejection).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskReason {
    pub source: AskSource,
    /// The validator that produced the verdict. A string on the wire because
    /// the engine-side identifier is a static str the protocol boundary does
    /// not share by reference.
    pub validator: String,
    pub detail: String,
    /// The autonomy level of the verdict, when the engine assigned one. Absent
    /// means unset: a message from a build before tiers existed, or a stage
    /// that does not yet classify its asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<RiskTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub containment_note: Option<String>,
}

/// Why a call was rejected without asking, wire form. Pairs a source with the
/// validator name and a one-sentence detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DenyReason {
    pub source: DenySource,
    pub validator: String,
    pub detail: String,
}

/// Why a call was allowed, wire form. Flattened: the engine-side containment
/// variant carries a proof token the frontend cannot verify and has no use
/// for, so the wire form drops the token and keeps only the label. The
/// conversion is one-way (engine to wire); a reverse construction is
/// deliberately not provided, because rebuilding the proof from wire would
/// demote it to decoration. Marked non_exhaustive so a future variant fails
/// safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AllowReason {
    UserRule,
    Consent,
    /// The containment layer proved the call is fenced. The proof token stays
    /// on the host side; the wire carries only the label.
    Containment,
    ModeDefault,
}

#[cfg(test)]
mod tests;
