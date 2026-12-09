//! A per-session cache of the checkpoint list and the latest manifest.
//!
//! A live turn reads its context every model call. The checkpoint list and
//! the latest manifest change only when a checkpoint is written, so the
//! store keeps them and goes to the log again only after a write. A store
//! that resumes a session starts empty and loads both on its first read.
//! Another process writing checkpoints for the same session is outside this
//! process's view; one host owns a session at a time.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use houyicoder_context::{CheckpointId, CheckpointManifest, SessionId};

/// One session's checkpoint list and latest manifest, shared so a read does
/// not clone the list or the manifest.
#[derive(Clone)]
pub(super) struct CheckpointView {
    pub(super) points: Arc<[CheckpointId]>,
    pub(super) manifest: Option<Arc<CheckpointManifest>>,
}

/// Every session's cached checkpoint view, under one lock.
#[derive(Default)]
pub(super) struct CheckpointViews {
    entries: Mutex<HashMap<SessionId, CheckpointView>>,
}

impl CheckpointViews {
    /// The cached view, when this process has loaded one.
    pub(super) fn get(&self, session: SessionId) -> Option<CheckpointView> {
        let entries = self.entries.lock().ok()?;
        entries.get(&session).cloned()
    }

    /// Install what a read of the log found.
    pub(super) fn put(&self, session: SessionId, view: CheckpointView) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(session, view);
        }
    }

    /// Fold a checkpoint this process just wrote into the cached view. A
    /// session with no cached view is left alone: the next read loads the
    /// log, which already holds the new checkpoint.
    pub(super) fn note_written(
        &self,
        session: SessionId,
        id: CheckpointId,
        manifest: &CheckpointManifest,
    ) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        let Some(view) = entries.get_mut(&session) else {
            return;
        };
        if !view.points.contains(&id) {
            let mut points = view.points.to_vec();
            points.push(id);
            view.points = Arc::from(points);
        }
        view.manifest = Some(Arc::new(manifest.clone()));
    }
}
