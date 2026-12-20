//! In-memory snapshot of served model context windows for one provider.
//!
//! The disk cache is read once on first lookup and replaced whenever a
//! refresh parses fresh metadata. The hot path reads the snapshot under a
//! read lock and never touches the filesystem.

use crate::served_models;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// Cache path plus the lazily loaded window map for one served endpoint.
pub(super) struct ServedWindowCache {
    cache_path: PathBuf,
    windows: RwLock<Option<BTreeMap<String, u32>>>,
}

impl ServedWindowCache {
    /// Create an empty snapshot that loads the given cache path on first use.
    pub(super) fn new(cache_path: PathBuf) -> Self {
        Self {
            cache_path,
            windows: RwLock::new(None),
        }
    }

    /// The disk path this snapshot hydrates from and the provider's default
    /// refresh writes to.
    pub(super) fn path(&self) -> &Path {
        &self.cache_path
    }

    /// Look up a model id, loading the cache file once on first use.
    pub(super) fn window(&self, model: &str) -> Option<u32> {
        let key = model.trim().to_lowercase();
        {
            let guard = self
                .windows
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(windows) = guard.as_ref() {
                return windows.get(&key).copied().filter(|window| *window > 0);
            }
        }
        let mut guard = self
            .windows
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            let loaded = served_models::load_cache(&self.cache_path)
                .map(|cached| cached.windows)
                .unwrap_or_default();
            *guard = Some(loaded);
        }
        guard
            .as_ref()
            .and_then(|windows| windows.get(&key))
            .copied()
            .filter(|window| *window > 0)
    }

    /// Replace the snapshot with freshly parsed metadata from the endpoint.
    pub(super) fn replace(&self, windows: &BTreeMap<String, u32>) {
        let mut guard = self
            .windows
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(windows.clone());
    }
}
