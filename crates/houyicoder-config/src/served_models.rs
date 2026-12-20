//! The provider-served model cache, a one-shot GET /v1/models snapshot
//! written by the provider crate at startup and read here synchronously.
//! It records served ids for catalog validation and context windows keyed by
//! lowercased model id.
//!
//! Missing or corrupt files yield no answer, which callers treat as unknown.
//! Window lookup is exact on the normalized id and never uses a family table.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(test)]
use std::env::temp_dir;
use std::fs::read_to_string;
#[cfg(test)]
use std::fs::remove_file;
#[cfg(test)]
use std::fs::write;
use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use std::process::id;

/// The on-disk cache holds the ids the provider said it serves, the context
/// window metadata keyed by lowercased id, and the fetch timestamp. Written
/// 0o600 by the provider and read here. A cache from an older build omits
/// windows and deserializes with an empty map.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServedModels {
    pub ids: Vec<String>,
    #[serde(default)]
    pub windows: BTreeMap<String, u32>,
    pub timestamp: u64,
}

/// The cache file path: the config-home cache dir, file served-models.json.
pub fn cache_path() -> PathBuf {
    crate::config_home()
        .join("cache")
        .join("served-models.json")
}

/// Load the cached ids. A missing or corrupt file yields an empty vec —
/// callers treat empty as "cannot check existence, skip the warning" rather
/// than "no model is served". Under test builds this returns empty without
/// touching disk: config unit tests would otherwise read a real-HOME cache
/// file a production run wrote, contaminating their no-warning assertions.
/// The served-check itself is tested via validate_catalog's explicit served
/// param; the production read→warn path is covered by a PTY journey on the
/// real binary.
pub fn cached_ids() -> Vec<String> {
    #[cfg(not(test))]
    {
        load_ids_at(&cache_path())
    }
    #[cfg(test)]
    {
        Vec::new()
    }
}

/// Read the cache at an explicit path. Returns the ids or empty on any
/// error (missing file, corrupt JSON). Public so the provider crate (which
/// writes the cache) and tests share one reader.
pub fn load_ids_at(path: &Path) -> Vec<String> {
    match read_to_string(path) {
        Ok(raw) => serde_json::from_str::<ServedModels>(&raw)
            .map(|p| p.ids)
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// Look up a cached context window for a model id. The query is trimmed and
/// lowercased before an exact match against the stored map, so case variants
/// resolve the same entry and a family substring never borrows another id.
/// Missing files, legacy caches without windows, unknown ids, and non-positive
/// values all yield None.
pub fn cached_model_window(path: &Path, model: &str) -> Option<u32> {
    let raw = read_to_string(path).ok()?;
    let parsed = serde_json::from_str::<ServedModels>(&raw).ok()?;
    let key = model.trim().to_lowercase();
    parsed.windows.get(&key).copied().filter(|w| *w > 0)
}

/// Whether a model id is in the served list. Exact match first, then
/// longest-id-first substring match, so qwen3.7-max matches a served qwen3
/// entry. Empty cache => false (cannot confirm; callers gate the warning on
/// cache presence, not on this bool, to avoid warning when we simply do not
/// know).
pub fn served_model_exists(model: &str) -> bool {
    exists_in(&cached_ids(), model)
}

/// Path/list-explicit variant for tests: does the model appear in the given
/// id list? Same match rule (exact then longest-id-first substring).
pub fn exists_in(ids: &[String], model: &str) -> bool {
    let m = model.to_lowercase();
    if ids.iter().any(|id| id.eq_ignore_ascii_case(model)) {
        return true;
    }
    // Longest-id-first so the most specific served id wins the substring
    // match (avoids a short id shadowing a longer one).
    let mut sorted: Vec<&String> = ids.iter().collect();
    sorted.sort_by(|a, b| {
        b.len()
            .cmp(&a.len())
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });
    sorted.iter().any(|id| m.contains(&id.to_lowercase()))
}

#[cfg(test)]
mod tests;
