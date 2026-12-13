//! Memory-list/show wire mirror. The /memory command asks the server for the
//! stored memories; these are the typed payloads the response carries so the
//! TUI renders the list (or one entry's body) without importing the engine
//! provider. The wire carries source as a lowercase label string (not the
//! enum) so the protocol crate stays free of the context types.

use serde::{Deserialize, Serialize};

/// Wire identity for one emitted set of memory changes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemoryChangeId(pub String);

/// The producer responsible for memory changes emitted together.
///
/// Forward-compatible: a future producer may emit an origin this enum does
/// not yet name. An unrecognized tag deserializes to Unknown so the event
/// survives rather than being dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryChangeOrigin {
    /// A save_memory call made by the primary agent.
    PrimaryAgent,
    /// Automatic extraction after a run.
    AutoMemory,
    /// Automatic memory consolidation.
    AutoDream,
    /// A producer the receiver does not yet name. Only produced by
    /// deserialization of an unrecognized tag; the producer never emits it.
    #[serde(other)]
    Unknown,
}

/// The operation applied to one memory key.
///
/// Forward-compatible: a future producer may emit an operation this enum
/// does not yet name. An unrecognized tag deserializes to Unknown rather
/// than failing the whole event, so the notice still lands with its key
/// and the unknown operation is shown rather than dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryOperation {
    /// A memory was stored for a key with no prior record.
    Created,
    /// A memory was stored for a key whose prior record differed.
    Updated,
    /// A memory was deleted.
    Deleted,
    /// A memory moved to the archive directory.
    Archived,
    /// A memory moved to a broader scope.
    Promoted,
    /// A memory moved to a narrower scope.
    Demoted,
    /// An operation the receiver does not yet name. Only produced by
    /// deserialization of an unrecognized tag; the producer never emits it.
    #[serde(other)]
    Unknown,
}

/// The scope a memory change was addressed to, so the notice's detail rows
/// name the scope and not only which key moved. The provider resolves the
/// scope to a storage root, which for a provider with a single root is the
/// same root whatever scope was named.
///
/// Forward-compatible: a future producer may write to a scope this enum does
/// not yet name, and a frame from a producer that predates the field carries
/// none at all. Both land on Unknown rather than failing the change, and the
/// renderer leaves an unknown scope out instead of naming one it was not told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryChangeScope {
    /// The user-global root: cross-project memories.
    User,
    /// The project root: machine-local memories for one repository, shared
    /// across its worktrees and meant to stay untracked.
    Project,
    /// The auto root: extractor and dream output.
    Auto,
    /// A scope this build does not know. Only produced by deserialization of
    /// an unrecognized tag or an absent field; the producer never emits it.
    #[serde(other)]
    Unknown,
}

/// An absent scope reads as unknown: the change still delivers its key and
/// operation, and the notice omits the scope rather than claiming one.
impl Default for MemoryChangeScope {
    fn default() -> Self {
        Self::Unknown
    }
}

impl MemoryChangeScope {
    /// The lowercase label a reader shows for this scope, or None when the
    /// scope is unknown and no root may be named. Each named label is the
    /// serde tag the wire carries, pinned as such by
    /// test_scope_serializes_lowercase, so a rename of a tag cannot silently
    /// diverge from what is rendered.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::User => Some("user"),
            Self::Project => Some("project"),
            Self::Auto => Some("auto"),
            Self::Unknown => None,
        }
    }
}

/// One successful memory operation mapped onto the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryChange {
    /// The exact memory key affected.
    pub key: String,
    /// The operation applied to the key.
    pub operation: MemoryOperation,
    /// The scope the change was addressed to. Absent on a frame from a
    /// producer that predates the field.
    #[serde(default)]
    pub scope: MemoryChangeScope,
}

/// Which turn a memory change belongs to, so a notice that lands after the
/// user has already moved on can say so instead of reading as the turn on
/// screen.
///
/// Forward-compatible: a future producer may classify a change under a
/// causality this enum does not yet name. An unrecognized tag deserializes
/// to Unknown so the event survives rather than being dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryChangeCausality {
    /// The change belongs to the turn that just completed.
    ThisTurn,
    /// The change does not belong to the turn now on screen, either because
    /// the session holds a newer user input or because the frontier could
    /// not be read.
    PreviousTurn,
    /// A causality the receiver does not yet name. Only produced by
    /// deserialization of an unrecognized tag; the producer never emits it.
    #[serde(other)]
    Unknown,
}

/// An absent tag reads as an earlier turn: a frame from a producer that
/// predates the field must still deliver its changes, and claiming the turn
/// now on screen would be the stronger claim of the two.
impl Default for MemoryChangeCausality {
    fn default() -> Self {
        Self::PreviousTurn
    }
}

/// One stored memory's frontmatter: key, one-line description, source label,
/// and modification time (seconds since the UNIX epoch). No body content —
/// the listing path reads no full bodies, so a /memory browse stays cheap
/// regardless of store size. The body is fetched on demand via MemoryShow.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemorySummaryEntry {
    pub key: String,
    pub description: String,
    /// Lowercase source label: user / feedback / project / reference.
    pub source: String,
    /// Lowercase scope label: user / project / auto — which storage root the
    /// topic lives in. Drives the /memory pane scope filter (per-project vs
    /// global vs auto-extracted).
    pub scope: String,
    pub mtime_secs: u64,
    /// Whether this entry currently resides in the archive directory rather
    /// than the active store. Defaults false on frames from older hosts.
    #[serde(default)]
    pub archived: bool,
}

/// The full body of one memory: key, content, source label, description, and
/// mtime. The response to a /memory <key> show request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryDetail {
    pub key: String,
    pub content: String,
    /// Lowercase source label: user / feedback / project / reference.
    pub source: String,
    pub description: String,
    pub mtime_secs: u64,
}

/// Which memory toggle a /memory toggle command flips. Serialized lowercase so
/// the wire form reads auto / dream (matches the in-pane labels the user sees).
/// The toggle flips one switch at a time; the response carries the full
/// snapshot so the pane re-renders both rows from one round-trip.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MemoryToggleWhich {
    Auto,
    Dream,
}

/// Snapshot of the memory toggles, the recap switch, and the recap idle
/// window, returned on a read or a flip so the /memory pane and the /status
/// Config tab render from one round-trip without importing the config crate.
/// The two memory switches default to true; the recap pair defaults to off and
/// the shipped window, so a payload from a host that predates them reads as a
/// session that never enabled a recap.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToggleState {
    pub auto_memory: bool,
    pub auto_dream: bool,
    /// The recap switch. Defaulted so a payload from a host that predates it
    /// reads as off rather than failing to parse.
    #[serde(default)]
    pub recap: bool,
    /// How long the session must sit idle before a recap is written. Zero is
    /// the value a host that predates the field sends, so the reader treats it
    /// as the shipped window rather than an instant trigger.
    #[serde(default)]
    pub recap_idle_secs: u64,
    /// The auto-approve countdown length in seconds. Zero disables the
    /// countdown, so an Auto session asks every Level 1 card. A host that
    /// predates the field sends zero, which reads as disabled rather than the
    /// shipped default: the two cannot be told apart from the message alone,
    /// and a disabled countdown is the safe reading rather than starting one
    /// the operator never chose.
    #[serde(default)]
    pub auto_approve_delay_secs: u64,
}

#[cfg(test)]
mod tests;
