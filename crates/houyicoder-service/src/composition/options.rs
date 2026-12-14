//! Presets for BuildRunnerOptions that select the on-disk stores.

use std::path::PathBuf;
use std::sync::Arc;

use houyicoder_memory::{FileDescriptorStore, LocalFileBackend};
use houyicoder_permission::RuleStore;

use super::BuildRunnerOptions;
use super::paths::session_log_root;

impl BuildRunnerOptions {
    /// Both stores on disk at the sid-keyed root when production persistence is
    /// opted in.
    pub fn disk(project: Option<String>, rule_store: Option<Arc<dyn RuleStore>>) -> Self {
        Self::disk_at(session_log_root(), project, rule_store)
    }

    /// The same preset at an explicit root, for a test isolating its session dir.
    pub fn disk_at(
        root: PathBuf,
        project: Option<String>,
        rule_store: Option<Arc<dyn RuleStore>>,
    ) -> Self {
        Self {
            project,
            rule_store,
            backend: Some(Box::new(LocalFileBackend::new(root.clone()))),
            descriptor_store: Some(Arc::new(FileDescriptorStore::new(root))),
            provider: None,
            no_sandbox: false,
            home: None,
            runtime: None,
            session: None,
            client_fs: None,
            client_mcp: Vec::new(),
        }
    }
}
