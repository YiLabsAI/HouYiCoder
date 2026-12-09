//! The assembly read: the current epoch's events and the latest manifest.

use std::sync::Arc;

use houyicoder_context::{ContextError, ContextSnapshot, SessionId};

use crate::SessionStore;
use crate::checkpoint_views::CheckpointView;
use crate::epoch_start;

impl SessionStore {
    /// Assemble the context: the session's events from its last clear
    /// boundary onward, plus the latest manifest when a checkpoint exists.
    /// The assembly cache answers when it holds the whole epoch.
    ///
    /// The log keeps the turns a clear archived because /resume reads them
    /// back; the live context is what followed the boundary. A manifest
    /// whose last event predates the boundary is dropped.
    pub async fn current_view(&self, session: SessionId) -> Result<ContextSnapshot, ContextError> {
        let mut events = match self.states.full_epoch(session) {
            Some(events) => events,
            None => self.backend.replay(session).await?,
        };
        let boundary = epoch_start(&events);
        if boundary > 0 {
            events.drain(..boundary);
        }
        let view = match self.checkpoints.get(session) {
            Some(view) => view,
            None => {
                let points = self.backend.list_checkpoints(session).await?;
                let manifest = match points.last().copied() {
                    Some(cp) => Some(Arc::new(self.backend.read_checkpoint(cp).await?)),
                    None => None,
                };
                let view = CheckpointView {
                    points: Arc::from(points),
                    manifest,
                };
                self.checkpoints.put(session, view.clone());
                view
            }
        };
        let last_checkpoint = view.points.last().copied();
        let manifest = view
            .manifest
            .filter(|manifest| events.iter().any(|event| event.id == manifest.last_event))
            .map(|manifest| (*manifest).clone());
        Ok(ContextSnapshot {
            session,
            events,
            last_checkpoint,
            rewind_points: view.points.to_vec(),
            manifest,
        })
    }
}
