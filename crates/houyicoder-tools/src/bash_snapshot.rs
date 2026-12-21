//! Snapshot a destructive shell command's writable roots before the command
//! runs, so the snapshot can revert it. Split the snapshot outcome by what it means,
//! not just Ok/Err, so a performance skip does not masquerade as a safety
//! refusal and a real failure does not slip through as a skip.
//!
//! The gate asked for the command and the user said yes on the premise that
//! undo exists. A snapshot failure removes that premise, so a real failure
//! refuses to run the command rather than letting it execute without recovery.

use std::env::temp_dir;
use std::fs::canonicalize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use houyicoder_api::sandbox::SandboxSession;
use houyicoder_protocol::extension::ToolError;
use tokio::runtime::Handle;
use tokio::task::spawn_blocking;

use crate::snapshot::{SnapshotStore, UndoEntry, UndoStack};

/// Snapshot the session's writable roots and push the entry onto the undo
/// stack, using the store's own copy-on-write policy probe. Returns
/// Ok(None) when the command proceeds with undo pushed; Ok(Some(notice))
/// when it proceeds without undo (a policy decline surfaced so the caller
/// can show the user undo is unavailable); Err when undo is genuinely
/// unavailable and the command must not run. See prepare_with_probe for the
/// per-outcome contract. The notice is returned (not eprintln'd) so the
/// caller can route it into the tool result, which reaches the transcript
/// and the user-facing render.
pub(crate) fn prepare(
    store: &SnapshotStore,
    stack: &Mutex<UndoStack>,
    session: &dyn SandboxSession,
) -> Result<Option<String>, ToolError> {
    prepare_with_probe(store, stack, session, SnapshotStore::check_reflink_policy)
}

/// The testable core of prepare: the policy probe is injected so the decline
/// branch (a performance skip, not a safety event) is exercisable on
/// platforms where the real probe never declines. The probe is run once;
/// the snapshot walk is then taken via snapshot_after_probe so the workspace
/// is not walked twice (the probe already paid the size traversal, and a
/// re-probe inside snapshot() would also race the threshold and report a
/// decline as a real failure).
///
/// Outcomes:
/// - policy decline (undo is possible but deliberately not paid for): run
///   the command; return a notice so the user is not misled into expecting
///   a restore. The decline reason is carried in the notice (the probe is
///   injected, so the reason is not always size).
/// - snapshot pushed: run the command (Ok(None)).
/// - real I/O failure or a poisoned undo stack: undo is genuinely
///   unavailable; refuse to run (Err).
///
/// The decline branch is not exercised by the real probe on copy-on-write
/// filesystems (APFS, btrfs, XFS) where it always returns Ok; it fires on
/// filesystems without reflink when the workspace exceeds the slow-copy
/// threshold. The injected form lets a test cover it regardless of platform.
pub(crate) fn prepare_with_probe(
    store: &SnapshotStore,
    stack: &Mutex<UndoStack>,
    session: &dyn SandboxSession,
    probe: fn(&SnapshotStore) -> std::io::Result<()>,
) -> Result<Option<String>, ToolError> {
    let workspace = store.workspace_root();
    let additional: Vec<PathBuf> = session
        .working_dirs()
        .into_iter()
        .map(PathBuf::from)
        .filter(|dir| !is_system_temp_root(dir) && !same_path(dir, workspace))
        .collect();
    match probe(store) {
        // Performance skip, not a safety event: undo is possible but
        // deliberately not paid for. Run the command; return a notice the
        // caller routes into the tool result so the user is not misled into
        // expecting a restore. Carry the probe's reason -- it is injected, so
        // the reason is not always "workspace too large".
        Err(e) => Ok(Some(format!(
            "bash: snapshot skipped ({e}); undo unavailable for this command"
        ))),
        Ok(()) => match store.snapshot_after_probe(&additional) {
            Ok(entry) => match stack.lock() {
                Ok(mut guard) => {
                    if let Some(evicted) = guard.push_evicting(entry) {
                        drop(guard);
                        reclaim_evicted_snapshot(store, evicted);
                    }
                    Ok(None)
                }
                Err(_) => Err(ToolError::Failed(
                    "bash: undo stack state is corrupted; refusing to run \
                     a destructive command without recovery"
                        .into(),
                )),
            },
            Err(e) => Err(ToolError::Failed(format!(
                "bash: snapshot failed ({e}); undo unavailable, refusing to \
                 run a destructive command without recovery"
            ))),
        },
    }
}

/// Whether path names the OS shared temporary directory itself (rather than
/// a project fixture directory created inside it). Shared temp roots hold
/// unrelated daemon-protected directories and are never workspace source.
fn is_system_temp_root(path: &Path) -> bool {
    let sys_temp = temp_dir();
    let candidates: [&Path; 3] = [Path::new("/tmp"), Path::new("/private/tmp"), &sys_temp];
    candidates.iter().any(|root| same_path(path, root))
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (canonicalize(a), canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn reclaim_evicted_snapshot(store: &SnapshotStore, evicted: UndoEntry) {
    if Handle::try_current().is_ok() {
        let root = match &evicted {
            UndoEntry::CoWSnapshot { store_path, .. } => store_path.parent().map(Path::to_path_buf),
            UndoEntry::BeforeImage { .. } => None,
        };
        if let Some(root) = root {
            drop(spawn_blocking(move || {
                SnapshotStore::reclaim_evicted_at(&root, evicted);
            }));
            return;
        }
    }
    store.reclaim_evicted(evicted);
}

#[cfg(test)]
mod tests;
