//! Construct and materialize session descriptors during assembly.

use super::*;
use houyicoder_context::{
    NameSource, PromptCoverage, SessionDescriptor, SessionDescriptorStore, SessionProvenance,
};
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Build a descriptor store at the configured sessions root.
pub fn disk_descriptor_store() -> Arc<dyn SessionDescriptorStore> {
    Arc::new(FileDescriptorStore::new(session_log_root()))
}

/// Build a descriptor store at an explicit sessions root.
pub fn disk_descriptor_store_at(root: PathBuf) -> Arc<dyn SessionDescriptorStore> {
    Arc::new(FileDescriptorStore::new(root))
}

/// Build the descriptor for a fresh session.
pub(crate) fn build_initial_descriptor(model: &str, project: Option<&str>) -> SessionDescriptor {
    let cwd = workspace_cwd(project.map(str::to_string));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    SessionDescriptor {
        name: None,
        name_source: NameSource::Auto,
        cwd,
        model: model.to_string(),
        provenance: SessionProvenance::Fresh,
        version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: now,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        // A fresh session is observed from its first event, so the first
        // prompt recorded later really is the first.
        prompt_coverage: PromptCoverage::Complete,
    }
}

#[cfg(test)]
mod tests;

/// Materialize a fresh descriptor on the first durable append.
pub(crate) fn materialize_hook(
    descriptor_store: Arc<dyn SessionDescriptorStore>,
    initial_descriptor: SessionDescriptor,
) -> Arc<dyn Fn(SessionId) + Send + Sync> {
    Arc::new(move |sid| {
        if let Err(e) = descriptor_store.write_descriptor(sid, &initial_descriptor) {
            tracing::warn!("session descriptor: materialize failed: {e}");
        }
    })
}
