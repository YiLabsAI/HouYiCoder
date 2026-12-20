//! The startup /v1/models fetch and cache write. The provider asks the
//! endpoint once which model ids it serves and any context windows the
//! response reports, then stores both in the config crate's served-models
//! cache.
//!
//! Fire-and-forget at startup and all-fault-tolerant. A failure degrades,
//! the caller debug-logs, the existing cache stays, and nothing surfaces.

use std::collections::{BTreeMap, HashSet};

use houyicoder_config::ServedModels;
use houyicoder_platform::host::fs::atomic_replace;
use serde_json::Value;
use std::fs::create_dir_all;
use std::fs::read_to_string;
use std::path::Path;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Parse the OpenAI-compatible /v1/models response body into the served id
/// list. Deduplicates (keep first occurrence), drops blank ids, and sorts
/// longest-id-first so the substring match in config prefers the most
/// specific served id. Pure so it is unit-testable without a network.
pub fn parse_response(body: &Value) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut ids: Vec<String> = Vec::new();
    if let Some(data) = body.get("data").and_then(Value::as_array) {
        for entry in data {
            if let Some(id) = entry.get("id").and_then(Value::as_str) {
                let trimmed = id.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_lowercase()) {
                    ids.push(trimmed.to_string());
                }
            }
        }
    }
    sort_longest_first(ids)
}

/// Extract positive context windows from the /v1/models body, keyed by
/// lowercased model id. The first id seen for a model wins, matching
/// parse_response, and each entry takes the first valid field in this priority
/// order, context_length, max_model_len, context_window, max_context_length,
/// max_input_tokens. Missing, zero, negative, non-integer, or out-of-range
/// values are ignored without disturbing the rest of the entry.
pub fn parse_model_windows(body: &Value) -> BTreeMap<String, u32> {
    const WINDOW_FIELDS: [&str; 5] = [
        "context_length",
        "max_model_len",
        "context_window",
        "max_context_length",
        "max_input_tokens",
    ];
    let mut seen = HashSet::new();
    let mut windows = BTreeMap::new();
    let Some(data) = body.get("data").and_then(Value::as_array) else {
        return windows;
    };
    for entry in data {
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            continue;
        };
        let key = id.trim().to_lowercase();
        if key.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        let window = WINDOW_FIELDS.iter().find_map(|field| {
            let raw = entry.get(*field)?.as_u64()?;
            u32::try_from(raw).ok().filter(|w| *w > 0)
        });
        if let Some(window) = window {
            windows.insert(key, window);
        }
    }
    windows
}

/// Longest-id-first (secondary: case-insensitive lexical) so a more specific
/// served id wins the substring match in config::exists_in.
fn sort_longest_first(mut ids: Vec<String>) -> Vec<String> {
    ids.sort_by(|a, b| {
        b.len()
            .cmp(&a.len())
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });
    ids
}

/// Write the cache atomically so a crash mid-write leaves either the old cache
/// or the new one, never a torn file, and two writers never share the temp path
/// one truncates while the other writes. Best-effort: a write failure is logged
/// and swallowed, because the cache is advisory and the process still runs
/// without it.
pub(crate) fn write_cache(path: &Path, ids: &[String], windows: &BTreeMap<String, u32>) {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    if let Err(e) = create_dir_all(dir) {
        tracing::warn!("served-models cache: create_dir_all failed: {e}");
        return;
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let payload = ServedModels {
        ids: ids.to_vec(),
        windows: windows.clone(),
        timestamp,
    };
    let Ok(json) = serde_json::to_string(&payload) else {
        return;
    };
    let replaced = atomic_replace(path, json.as_bytes());
    if let Err(e) = replaced {
        tracing::warn!("served-models cache: atomic replace failed: {e}");
    }
}

/// Read the cache at an explicit path for the refresh comparison. A missing or
/// corrupt file returns None so the caller rewrites it.
pub(crate) fn load_cache(path: &Path) -> Option<ServedModels> {
    let raw = read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

#[cfg(test)]
mod tests;
