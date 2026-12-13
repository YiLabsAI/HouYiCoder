//! The persistence port for session records and its file-backed
//! implementation.
//!
//! The in-memory store is the authority for the live process; a registry is
//! attached only when records must survive across processes. The contract is
//! single-writer-per-session, which the composition root satisfies by keeping
//! one live runner per session.

use std::fs::create_dir_all;
use std::fs::read;
#[cfg(test)]
use std::fs::read_dir;
use std::fs::remove_file;
use std::fs::rename;
use std::fs::write;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::process::id;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use houyicoder_context::SessionId;
use houyicoder_platform::host::fs::temp_name_for;

use super::record::SessionRecord;
use super::state::LifecycleError;

/// A per-writer sequence so two writes from one process go to distinct temp
/// files. The contract is single-writer-per-session, but a burst of writes to
/// one session must not truncate a temp file another write is still filling.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The persistence port for session records. Object-safe so the store holds
/// a single shared dispatcher. The in-memory fast path skips this entirely;
/// an impl is attached when records must survive across processes.
///
/// The contract is single-writer-per-session: the composition root serializes
/// writes to a given session id (one live runner at a time owns a session).
/// A multi-writer impl needs an external lock and is deferred.
pub trait SessionRegistry: Send + Sync {
    /// Persist a record. An existing record for the same session id is
    /// overwritten atomically (a reader never sees a partial file).
    fn register(&self, record: &SessionRecord) -> Result<(), LifecycleError>;

    /// Read a record by session id. None when no record is persisted.
    fn load(&self, session_id: SessionId) -> Result<Option<SessionRecord>, LifecycleError>;

    /// Delete a record by session id. Missing is a no-op (not an error) so
    /// the handoff path can drop a file without a race-check.
    fn remove(&self, session_id: SessionId) -> Result<(), LifecycleError>;
}

/// A file-backed SessionRegistry: one JSON file per session id, named by the
/// ULID display string, under a root directory. Atomic write via tmp + rename
/// so a reconnecting reader never sees a half-written record.
///
/// V1 limitation: single-writer-per-session is assumed. Two processes writing
/// the same session id concurrently race and the last rename wins; a real
/// multi-writer needs a lock file or a single-owner server. The composition
/// root serializes writes today (one runner owns a session at a time), so the
/// assumption holds for v1.
#[derive(Clone)]
pub struct FileSessionRegistry {
    root: PathBuf,
}

impl FileSessionRegistry {
    /// Open a registry rooted at the given directory. The directory is
    /// created (recursively) if missing; existing records are readable as-is.
    pub fn open(root: PathBuf) -> Result<Self, LifecycleError> {
        create_dir_all(&root).map_err(|_| LifecycleError::Io)?;
        Ok(Self { root })
    }

    fn path_for(&self, session_id: SessionId) -> PathBuf {
        self.root.join(format!("{}.json", session_id))
    }

    fn write_record(&self, record: &SessionRecord) -> Result<(), LifecycleError> {
        let path = self.path_for(record.session_id);
        let file_name = format!("{}.json", record.session_id);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = self.root.join(temp_name_for(&file_name, id(), seq));
        let bytes = serde_json::to_vec(record).map_err(|_| LifecycleError::Io)?;
        // Write then rename in one fallible step so a failure at either point
        // takes the same cleanup. A write failure skips the rename, and the
        // temp file is removed on the way out so a failed record does not
        // leave a stray file behind.
        let published = write(&tmp, bytes).and_then(|()| rename(&tmp, &path));
        if published.is_err() {
            Self::remove_temp(&tmp);
            return Err(LifecycleError::Io);
        }
        Ok(())
    }

    /// Remove a transient temp file after a failed write or rename. A write
    /// that fails before creating the file leaves nothing to remove, so a
    /// missing file is expected and stays quiet. Any other failure is reported,
    /// since the temp path names the file that could not be cleaned.
    fn remove_temp(tmp: &Path) {
        match remove_file(tmp) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(?error, path = %tmp.display(), "failed to remove temp file");
            }
        }
    }

    /// Drop every persisted record under the root. Test-only helper so a
    /// test suite can reset between cases without leaking records across
    /// runs. Production callers never need to wipe a registry this way
    /// (cancel + handoff already remove their files).
    #[cfg(test)]
    pub fn clear(&self) {
        if let Ok(entries) = read_dir(&self.root) {
            for e in entries.flatten() {
                drop(remove_file(e.path()));
            }
        }
    }
}

impl SessionRegistry for FileSessionRegistry {
    fn register(&self, record: &SessionRecord) -> Result<(), LifecycleError> {
        self.write_record(record)
    }

    fn load(&self, session_id: SessionId) -> Result<Option<SessionRecord>, LifecycleError> {
        let path = self.path_for(session_id);
        if !path.exists() {
            return Ok(None);
        }
        let bytes = read(&path).map_err(|_| LifecycleError::Io)?;
        let record: SessionRecord =
            serde_json::from_slice(&bytes).map_err(|_| LifecycleError::Io)?;
        Ok(Some(record))
    }

    fn remove(&self, session_id: SessionId) -> Result<(), LifecycleError> {
        let path = self.path_for(session_id);
        if path.exists() {
            remove_file(&path).map_err(|_| LifecycleError::Io)?;
        }
        Ok(())
    }
}
