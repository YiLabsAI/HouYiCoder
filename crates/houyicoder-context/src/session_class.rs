//! What a directory in the sessions root is, answered once for the whole tree.
//!
//! Every reader of the store needs the same two answers about a directory:
//! whether it holds one of the user's sessions, and where a given session's
//! files live. Answered separately they diverge, so the number a user is told
//! can disagree with the rows they see, and a session can be listed without
//! being openable.

use std::fs;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::ErrorKind;
use std::io::Result;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use houyicoder_platform::host::fs::OWNER_ONLY_FILE_MODE;
use houyicoder_platform::host::fs::set_creation_mode;
use houyicoder_platform::host::fs::tighten_owner_only;

use crate::{SessionDescriptor, SessionEvent, SessionId, SessionLogEntry, SessionProvenance};
use fs::File;
use std::cmp::Reverse;
use std::ops::ControlFlow;

/// The event log a session's directory holds.
pub const LOG_FILE: &str = "log.jsonl";
/// The descriptor a session's directory holds.
pub const DESCRIPTOR_FILE: &str = "session.json";
/// The offset index a session's directory may hold beside its log. Derived from
/// the log and rebuildable from it, so a directory without one is complete
/// rather than broken, and a directory holding a bad one loses speed and
/// nothing else.
pub const INDEX_FILE: &str = "log.index";
/// The directory a session's checkpoint manifests live in. The store writes
/// it and the reclaim pass reads it, so both name it here.
pub const CHECKPOINT_DIR: &str = "checkpoints";
/// The directory holding one write's prepared and committed records, each
/// write under a name of its own. The write path creates it and the reclaim
/// pass reads it, so both name it here: a record the pass does not scan would
/// let the bytes a write backs up be reclaimed while the record still points
/// at them.
pub const FILE_TRANSACTION_DIR: &str = "file-transactions";
/// The single-writer guard a session's directory holds, empty and never read:
/// only the kernel lock on the open handle carries meaning. A resume, a
/// serving host, and the retention pass all name it here, so a probe and an
/// acquire can never drift onto different files.
pub const LOCK_FILE: &str = "session.lock";
/// How much of a log's head is read to find the delegation a child wrote
/// there. A delegation record holds two ids, a type name, and its own
/// second, so this bound is generous for what it looks for and small enough
/// to read per descriptor-less directory.
const HEAD_BYTES: u64 = 4096;

/// The directory a session's files live in, under the store root.
///
/// The store names a directory with the sid's display form, but a store may
/// hold directories named in the ULID spelling -- written before the uuid
/// format, or seeded from an id in that form -- so a path rebuilt from the id
/// alone can miss the files a scan just read. Both spellings are tried and the
/// one on disk wins; with neither present the display form is returned, which
/// is where a new session is written.
pub fn session_dir(root: &Path, sid: SessionId) -> PathBuf {
    let dir = root.join(sid.to_string());
    if dir.is_dir() {
        return dir;
    }
    let ulid = root.join(sid.ulid_name());
    if ulid.is_dir() {
        return ulid;
    }
    dir
}

/// What a directory in the sessions root is, judged from files on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionClass {
    /// Resumable: a log plus a descriptor recording no parent.
    User,
    /// A sub-agent session: its descriptor, or the delegation its own log
    /// opens with, names the parent that started it.
    SubAgent,
    /// A log with no descriptor and no parent named in it: a leftover from a
    /// test run, or a session whose lineage was never written.
    LogOnly,
    /// Neither log nor descriptor: the directory a process leaves when it takes
    /// the lock and appends nothing.
    Shell,
}

/// The delegation a session's own log opens with: the parent it was
/// delegated from, the agent type it ran as, and when the session was
/// created -- the second that record carries, since the delegation is that
/// session's first record. The log holds milliseconds and the descriptor
/// holds seconds, so the record's unit is converted where the record is
/// read and no reader carries the difference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentLink {
    pub parent_session_id: String,
    pub subagent_type: String,
    pub created_at_secs: u64,
}

/// A classified directory: its id, class, and last-active second.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub sid: SessionId,
    /// The directory the entry was scanned from, already joined onto the
    /// root. A directory name may be in a legacy id format, whose spelling
    /// differs from the sid's display form, so a caller that rebuilds this
    /// path from the id can miss the files it holds: a consumer of a scan
    /// result reads the session through this, and a caller holding only an id
    /// reads it through session_dir.
    pub path: PathBuf,
    pub class: SessionClass,
    /// The descriptor the class was judged from, carried so the caller does not
    /// read it again. None for a shell: a directory with no log is a shell
    /// whatever its descriptor says, so that descriptor is never read.
    pub descriptor: Option<SessionDescriptor>,
    /// The parent this session's log names, read only where the descriptor left
    /// the question open. Carried for the same reason as the descriptor: whoever
    /// needs this session's lineage reads it here rather than opening the log
    /// again.
    pub parent: Option<ParentLink>,
    /// The log's mtime, else the directory's mtime. Zero when neither is
    /// readable.
    pub last_active: u64,
}

impl SessionEntry {
    /// Whether this is one of the user's sessions: what the store count, the
    /// retention cap, and the resume picker all ask, so no two of them can
    /// disagree. A sub-agent session is excluded because it is not the user's
    /// to resume; a shell because it has nothing to resume; a log with no
    /// descriptor and no parent because nothing says whose it is, and a
    /// directory the user cannot tell apart from a sub-agent's should not be
    /// counted or listed as one of theirs.
    pub fn is_user_session(&self) -> bool {
        self.class == SessionClass::User
    }
}

/// The rule, over the three facts that decide it: whether a log is there,
/// what the descriptor says, and the parent the log names.
///
/// The descriptor decides when it is there. The two lineage sources cannot
/// disagree: a delegation is written to the child's log and to its descriptor
/// at the same boundary, from the same facts, so the log only answers where
/// the descriptor is missing.
pub fn classify(
    has_log: bool,
    provenance: Option<&SessionProvenance>,
    parent: Option<&ParentLink>,
) -> SessionClass {
    match (has_log, provenance) {
        (false, _) => SessionClass::Shell,
        (true, Some(SessionProvenance::SpawnedBy { .. })) => SessionClass::SubAgent,
        (true, Some(_)) => SessionClass::User,
        (true, None) if parent.is_some() => SessionClass::SubAgent,
        (true, None) => SessionClass::LogOnly,
    }
}

/// A directory that could be a session, holding only the facts that are cheap
/// to take for every directory in the store.
struct Candidate {
    sid: SessionId,
    path: PathBuf,
    last_active: u64,
}

impl Candidate {
    /// The classified entry: reads this directory's descriptor and judges the class.
    fn classified(self) -> SessionEntry {
        let log = self.path.join(LOG_FILE);
        let has_log = log.is_file();
        // A shell is a shell whatever its descriptor says, so a directory with no
        // log is not parsed. Shells are the class that accumulates fastest, and
        // parsing one per launch would tax every scan.
        let descriptor = if has_log {
            read_descriptor(&self.path)
        } else {
            None
        };
        // The log is opened only where the descriptor left the lineage open, so
        // a store whose sessions all have descriptors pays nothing here.
        let parent = if has_log && descriptor.is_none() {
            read_parent_link(&log)
        } else {
            None
        };
        let class = classify(
            has_log,
            descriptor.as_ref().map(|d| &d.provenance),
            parent.as_ref(),
        );
        SessionEntry {
            sid: self.sid,
            path: self.path,
            class,
            descriptor,
            parent,
            last_active: self.last_active,
        }
    }
}

/// Every directory under root whose name is a session id, with the cheap facts:
/// a directory whose name is not a session id is not a session, so the block
/// store and index directories are skipped rather than examined. Read-only and
/// best-effort: an unreadable root yields nothing, an unreadable log or
/// directory yields an unknown last-active, and neither fails the scan.
fn candidates(root: &Path) -> Vec<Candidate> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(sid) = dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(SessionId::from_display_string)
        else {
            continue;
        };
        let last_active = file_secs(&dir.join(LOG_FILE))
            .or_else(|| file_secs(&dir))
            .unwrap_or(0);
        out.push(Candidate {
            sid,
            path: dir,
            last_active,
        });
    }
    out
}

/// Classify every session directory under root in one pass.
///
/// An unreadable descriptor leaves the lineage unknown rather than failing the
/// scan, and a lock is never consulted: it says someone is writing, not that a
/// session exists.
pub fn scan_sessions(root: &Path) -> Vec<SessionEntry> {
    candidates(root)
        .into_iter()
        .map(Candidate::classified)
        .collect()
}

/// The user's own sessions, newest-active first, at most limit of them.
///
/// The class comes from the rule the full scan applies; what is bounded is the
/// descriptor reads. Directories are ranked on the cheap fact first and their
/// descriptors are read in that order, so a store holding thousands of sub-agent
/// directories pays no parse for a row the limit would drop. The limit decides
/// the ranking, so the result is the top of the same order rather than a list
/// cut to size, and only a caller whose own output is bounded by the same limit
/// may ask for one. A limit of zero asks for none of them.
pub fn recent_user_sessions(root: &Path, limit: usize) -> Vec<SessionEntry> {
    let mut out = Vec::new();
    walk_recent_user_sessions(root, limit, |entry| {
        out.push(entry);
        ControlFlow::Continue(())
    });
    out
}

/// Walk the store's user sessions newest-active first, calling visit for
/// each one until max_entries user sessions have been visited or visit
/// returns Break. A limit of zero visits none.
pub fn walk_recent_user_sessions(
    root: &Path,
    max_entries: usize,
    mut visit: impl FnMut(SessionEntry) -> ControlFlow<()>,
) {
    if max_entries == 0 {
        return;
    }
    let mut candidates = candidates(root);
    candidates.sort_by_key(|candidate| Reverse(candidate.last_active));
    let mut seen = 0;
    for candidate in candidates {
        if seen >= max_entries {
            break;
        }
        let entry = candidate.classified();
        if entry.is_user_session() {
            seen += 1;
            if visit(entry).is_break() {
                break;
            }
        }
    }
}

/// Where a paged walk continues: one session and when it was last active.
///
/// Activity orders the walk because the store is most valuable newest first,
/// while the id breaks a tie so a page boundary inside one second still
/// advances. Both parts come from the directory alone, so ordering a page
/// costs no file read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageCursor {
    /// The session's log mtime, else its directory's, in seconds.
    pub last_active: u64,
    /// The session the walk resumes below.
    pub sid: SessionId,
}

/// One page of the store, newest-active first, for a caller that walks the
/// whole store across several launches.
///
/// The cursor is the last entry a previous page returned and the next page
/// continues below it; None starts from the newest session. A descriptor is
/// read only for a page member that holds a log, and a caller that must bound
/// its work per launch advances the cursor instead of returning to the same
/// newest sessions every time. A session rewritten between two passes moves
/// above the cursor and is seen again after the walk wraps, which costs a
/// repeat and skips nothing.
pub fn session_page(root: &Path, before: Option<PageCursor>, limit: usize) -> Vec<SessionEntry> {
    let mut candidates: Vec<Candidate> = candidates(root)
        .into_iter()
        .filter(|candidate| {
            before.is_none_or(|before| {
                (candidate.last_active, candidate.sid) < (before.last_active, before.sid)
            })
        })
        .collect();
    candidates.sort_by_key(|candidate| Reverse((candidate.last_active, candidate.sid)));
    candidates.truncate(limit);
    candidates.into_iter().map(Candidate::classified).collect()
}

/// The parent one session's log names, read from its head. None when the
/// session has no log, its head does not parse, or its first record is not a
/// delegation. A caller holding one session id asks about that session
/// without scanning the whole store.
pub fn session_parent_link(root: &Path, session: SessionId) -> Option<ParentLink> {
    read_parent_link(&session_dir(root, session).join(LOG_FILE))
}

/// When the session's log began, in seconds since the epoch. None when the
/// log is missing or its head does not parse. A record written for a session
/// that already has a log states when that session started, not when the
/// record was written.
pub fn session_started_at(root: &Path, session: SessionId) -> Option<u64> {
    read_head_entry(&session_dir(root, session).join(LOG_FILE)).map(|entry| entry.ts / 1000)
}

/// Read and parse one session's descriptor. None when absent or unreadable.
fn read_descriptor(dir: &Path) -> Option<SessionDescriptor> {
    let bytes = fs::read(descriptor_path(dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The delegation a session's log opens with. A child writes it as its first
/// durable record, at the boundary that opens the session, so the head is
/// that record and the instant it carries is the session's creation second.
/// Any other first record, an unreadable log, or a line past the head bound
/// means no delegation is recorded: the class then rests on the descriptor
/// alone.
fn read_parent_link(log: &Path) -> Option<ParentLink> {
    let entry = read_head_entry(log)?;
    match entry.event {
        SessionEvent::ChildDelegated {
            parent_session_id,
            subagent_type,
        } => Some(ParentLink {
            parent_session_id,
            subagent_type,
            created_at_secs: entry.ts / 1000,
        }),
        _ => None,
    }
}

/// The first record of one session's log, or None when the log is missing,
/// its first line does not parse, or that line runs past the head bound.
fn read_head_entry(log: &Path) -> Option<SessionLogEntry> {
    let file = File::open(log).ok()?;
    let mut head = String::new();
    BufReader::new(file)
        .take(HEAD_BYTES)
        .read_line(&mut head)
        .ok()?;
    serde_json::from_str(&head).ok()
}

fn descriptor_path(dir: &Path) -> PathBuf {
    dir.join(DESCRIPTOR_FILE)
}

/// What a probe of a session's lock file finds right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLockState {
    /// No process holds the session, or it was never opened.
    Free,
    /// Another holder has the lock, so opening or removing the session now
    /// would race its writer.
    Held,
    /// The lock file could not be read, so its state is unknown. Counted as
    /// held: an ambiguous lock must never read as free.
    Unreadable,
}

/// Open an existing lock file without creating one. The file is a sentinel
/// whose bytes are never read, so the open never truncates: it can reach a
/// file a live holder owns.
///
/// The handle opens writable because Windows refuses to lock a handle it
/// cannot write through, and owner-only on unix so a lock on a shared sessions
/// root cannot be held against its owner by another local user.
pub fn open_lock_file(path: &Path) -> Result<File> {
    open_lock(path, false)
}

/// Open a lock file, creating it owner-only when it is missing. Creating is
/// how a caller reserves a session: a later open contends on the same file
/// instead of making a fresh one.
pub fn create_lock_file(path: &Path) -> Result<File> {
    open_lock(path, true)
}

/// The shared open. The mode is stated on every handle rather than only at
/// creation, because a file an earlier build left wider stays wider until an
/// open repairs it, and it guards the same session either way.
fn open_lock(path: &Path, create: bool) -> Result<File> {
    let mut open = OpenOptions::new();
    open.create(create).write(true).truncate(false);
    set_creation_mode(&mut open, OWNER_ONLY_FILE_MODE);
    let file = open.open(path)?;
    tighten_owner_only(path)?;
    Ok(file)
}

/// Whether a session's lock is held right now. A session with no lock file
/// was never opened by a holder, so absence reads as free; nothing in the
/// product deletes a held lock file, and a hand deletion falls back to the
/// same answer a fresh session gives.
///
/// The probe never creates the file, so it cannot leave a lock behind on a
/// session that had none. It answers a moment, not a reservation: a caller
/// that must not race a writer still takes the lock for real before writing.
pub fn session_lock_state(sessions_root: &Path, sid: SessionId) -> SessionLockState {
    let path = session_dir(sessions_root, sid).join(LOCK_FILE);
    match open_lock_file(&path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => SessionLockState::Free,
            Err(TryLockError::WouldBlock) => SessionLockState::Held,
            Err(TryLockError::Error(_)) => SessionLockState::Unreadable,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => SessionLockState::Free,
        Err(_) => SessionLockState::Unreadable,
    }
}

/// What an attempt to take a session's lock for an operation that must not
/// race a live session, such as removing its directory, finds. Held and
/// Unreadable match the probe's states; Acquired is what that probe reports
/// as Free, with the guard that keeps the lock. A missing directory reads as
/// Absent here and as Free from the probe.
pub enum SessionLockOutcome {
    /// The lock is held here. Keep the value until the operation ends.
    Acquired(SessionLockGuard),
    /// Another holder owns the lock.
    Held,
    /// The session directory is gone, so there is no lock to take. A delete
    /// that races another delete ends here instead of reporting an error.
    Absent,
    /// The lock could not be opened or locked for a reason other than
    /// contention, so nothing can be concluded about its holder.
    Unreadable,
}

/// An exclusive session lock, released when the value drops.
pub struct SessionLockGuard {
    file: File,
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        drop(self.file.unlock());
    }
}

/// Take a session's lock for an operation that must not race a writer. The
/// caller holds the returned guard across the operation, so a process that
/// already holds the session contends on the same lock and is turned away.
/// Once the operation unlinks this lock file, a process that opens the
/// session afterwards creates a new one, so the guard covers the holders
/// present when it was taken, not later arrivals.
///
/// Unlike session_lock_state, this creates the file, because the operation it
/// guards needs the reservation rather than a reading.
pub fn try_session_lock(sessions_root: &Path, sid: SessionId) -> SessionLockOutcome {
    let path = session_dir(sessions_root, sid).join(LOCK_FILE);
    match create_lock_file(&path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => SessionLockOutcome::Acquired(SessionLockGuard { file }),
            Err(TryLockError::WouldBlock) => SessionLockOutcome::Held,
            Err(TryLockError::Error(_)) => SessionLockOutcome::Unreadable,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => SessionLockOutcome::Absent,
        Err(_) => SessionLockOutcome::Unreadable,
    }
}

fn file_secs(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(epoch_secs(modified))
}

fn epoch_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
