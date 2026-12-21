//! The context layer: the ContextBackend storage
//! interface, the SessionLogEntry wire types, and context-window assembly.
//!
//! The append-only event log is the source of truth; compaction is
//! view-selection, not destruction — the raw log is never mutated. This crate
//! owns the storage INTERFACE (ContextBackend) and the wire types that cross
//! to backends. Backends (InMemory, LocalFile, sqlite, cloud) live in the
//! memory layer and impl ContextBackend — memory depends on this crate,
//! not the reverse (dependency inversion: the interface lives in the calling
//! layer).
//!
//! Disentangled from MemoryProvider (the semantic-recall interface, in the
//! memory layer): ContextStore keeps full-fidelity history; MemoryProvider
//! extracts facts. ContextStore makes MemoryProvider's lossy extraction safe
//! because the raw transcript is never destroyed.
//!
//! Engine-facing replay, hash-chain computation, and view assembly
//! (SessionStore wrapping a ContextBackend) live in the session layer.

// The modules are private and re-exported by name: the split between them is
// mechanical (it keeps each file under the size gate), so it must not harden
// into public contract, and a named list is what keeps a new pub item in a
// submodule from widening the API on its own.
mod hook_types;
mod memory_index;
mod memory_types;
mod sandbox_types;
pub use hook_types::{HookErrorKind, HookEventKind, HookFirePayload, HookVerdictKind};
pub use memory_index::{MEMORY_INDEX_GROUPS, memory_index_row, render_memory_index_groups};
pub use memory_types::{
    MemoryEntry, MemoryError, MemoryOrigin, MemoryRankHit, MemoryRecallStats, MemoryScope,
    MemorySummary, MemoryType, is_cjk, memory_age_days, memory_age_label, memory_freshness_text,
    tokens_for,
};
pub use sandbox_types::{DirEntry, ExecConfig, ExecResult, SandboxError};

/// The storage interface: the ContextBackend trait and its error type.
mod backend;
pub use backend::{
    BlockWindow, ContextBackend, ContextError, LenientRead, LogRangeRead, MAX_WINDOW_BYTES,
    ReverseRead,
};

/// The session descriptor written alongside the event log.
mod descriptor;
pub use descriptor::{
    DescriptorUpdate, NameSource, PromptCoverage, PromptRecord, SessionDescriptor,
    SessionDescriptorError, SessionDescriptorStore, SessionProvenance,
};

/// What a session is about: which user input states the work and how it is
/// recorded on the descriptor. Public as a namespace for the same reason as
/// session_class -- it is one domain subject with its own rule, not a
/// mechanical file split.
pub mod session_intent;
pub use session_intent::lacks_task;

/// What a directory in the sessions root is and where a session's files live,
/// answered once for every reader of the store. Public as a namespace rather
/// than re-exported into the crate root: it is one domain subject with its own
/// name, not a mechanical file split, and a reader reaching for it should read
/// the module that holds the rule.
pub mod session_class;
pub use session_class::walk_recent_user_sessions;

/// The compaction plan types (Disposition, TurnGroup, CheckpointManifest,
/// ContextSnapshot).
mod plan;
pub use plan::{CheckpointManifest, ContextSnapshot, Disposition, TurnGroup};

/// The identifier newtypes (session, event, checkpoint ids + the two hash
/// wrappers a logged event carries).
mod ids;
pub use ids::{AgentId, BlockHash, CheckpointId, EventId, MemoryChangeId, PrevHash, SessionId};

/// The on-disk contract of a session log's offset index: the header, the
/// fixed-size entries, the length arithmetic a reader bounds itself by, the
/// checks a file has to pass to be read at all, and the seeked reader a
/// single-position query opens.
mod log_index;
pub use log_index::{
    ENTRY_LEN, HEADER_LEN, LogIndex, LogIndexEntry, LogIndexHeader, LogIndexReader,
    SAMPLE_INTERVAL_BYTES, entry_at, entry_count, readable_len,
};

/// Publishing a small file whole, for the records a reader must be able to
/// trust after a crash.
mod durable;
pub use durable::{WriteError, write_atomic};

/// The append-only log's wire types (SessionLogEntry + the vocabulary of what a
/// record can be).
mod event;
pub use event::{
    CachedBlockDecision, CachedModelView, CachedRead, CompactionOrigin, ContextRecallMode,
    MemoryRecallOrigin, NotificationTopic, PermissionVerdict, PromptFingerprintFields, ReadActor,
    ReadOutcome, RecapSource, RecapUsage, RunCompletionStatus, SessionEvent, SessionLogEntry,
    ToolDiff, TruncationSignal, ViewForm,
};
