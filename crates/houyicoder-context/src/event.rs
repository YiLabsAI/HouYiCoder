//! The append-only log's durable types: one logged record (SessionLogEntry)
//! and the vocabulary of what a record can be (SessionEvent). Every variant
//! is serialized into a session log that a later build has to read back, so
//! these types carry the log's compatibility contract.

use serde::{Deserialize, Serialize};

use crate::ids::{EventId, PrevHash, SessionId};

/// The block-store observability records the log carries.
mod cas;
pub use cas::{CachedBlockDecision, CachedModelView, CachedRead, ReadActor, ReadOutcome, ViewForm};

/// Constructors that centralize a record's field set.
mod construct;

/// Why a memory recall was written: the turn's selection or a failure lesson.
mod recall_origin;
pub use recall_origin::MemoryRecallOrigin;

mod context_recall;
pub use context_recall::ContextRecallMode;

mod compaction_origin;
pub use compaction_origin::CompactionOrigin;

/// Default for a measured ledger: a return written before the flag existed
/// carried the figures its writer measured, so an absent flag reads as
/// measured rather than as unknown.
fn measured_by_default() -> bool {
    true
}

/// The whole-file change a write-style tool carried, beside its output.
mod diff;
pub use diff::ToolDiff;

/// The classifications a logged record states about an outcome.
mod verdicts;
pub use verdicts::{PermissionVerdict, RunCompletionStatus, TruncationSignal};

/// The recap records a log carries: what started a recap and what it cost.
mod recap;
pub use recap::{RecapSource, RecapUsage};

/// The reasons a notification was injected into a session's context.
mod notification;
pub use notification::NotificationTopic;

/// The request-prefix digests a session persists beside a turn's usage.
mod fingerprint;
pub use fingerprint::PromptFingerprintFields;

/// The event vocabulary the log stores.
mod vocabulary;
pub use vocabulary::SessionEvent;

/// One record in the append-only session log. The wire type stored by a
/// ContextBackend. Replay walks entries in append order; the tool_use/
/// tool_result pair invariant (a ToolResult links back to its ToolCall via
/// call_id) must survive every cut — a replay or view that orphans one half
/// is a bug.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionLogEntry {
    pub id: EventId,
    pub session: SessionId,
    pub ts: u64,
    pub prev_hash: Option<PrevHash>,
    /// The session event this record carries.
    pub event: SessionEvent,
}

#[cfg(test)]
mod tests;
