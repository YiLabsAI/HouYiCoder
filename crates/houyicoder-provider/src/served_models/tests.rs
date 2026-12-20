use super::*;
use houyicoder_config::load_ids_at;
use std::env::temp_dir;
use std::fs;
use std::process::id;

/// A write followed by a read returns the ids that went in, and leaves no temp
/// behind, which is the contract the atomic replace holds across two writers
/// and a crash. Exercises the write path without a network mock so the coverage
/// build sees it run.
#[test]
fn test_write_cache_roundtrip() {
    let dir = temp_dir().join(format!("served-cache-{}", id()));
    fs::create_dir_all(&dir).expect("a temp dir for the cache");
    let cache = dir.join("cache.json");
    let mut windows = BTreeMap::new();
    windows.insert("alpha".to_string(), 131_072);
    write_cache(&cache, &["alpha".into(), "beta".into()], &windows);
    let ids = load_ids_at(&cache);
    assert_eq!(
        ids,
        vec!["alpha", "beta"],
        "the cache holds what was written"
    );
    assert_eq!(
        houyicoder_config::cached_model_window(&cache, "alpha"),
        Some(131_072),
        "the cache holds the parsed window"
    );
    let leftover: Vec<_> = fs::read_dir(&dir)
        .expect("list the dir")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".cache.json.")
        })
        .collect();
    assert!(leftover.is_empty(), "no temp file is left behind");
    fs::remove_dir_all(&dir).ok();
}

/// A replace that cannot rename a temp over its target is swallowed rather than
/// panicking, so a bad target path never stops the startup that fired the write.
/// The target is a directory, so a file cannot rename over it.
#[test]
fn test_write_cache_handles_failure() {
    let root = temp_dir().join(format!("served-fail-{}", id()));
    fs::create_dir_all(&root).expect("a root for the bad target");
    let target = root.join("target");
    fs::create_dir_all(&target).expect("the target is a directory");
    write_cache(&target, &["x".into()], &BTreeMap::new());
    assert!(target.is_dir(), "the directory target is untouched");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn test_parse_extracts_data_ids() {
    let body: Value = serde_json::json!({
        "data": [
            {"id": "qwen3.7-max", "object": "model"},
            {"id": "glm-5.2", "object": "model"},
        ]
    });
    assert_eq!(parse_response(&body), vec!["qwen3.7-max", "glm-5.2"]);
}

#[test]
fn test_parse_dedups_case_insensitive() {
    let body: Value = serde_json::json!({
        "data": [{"id": "qwen3.7-max"}, {"id": "QWEN3.7-MAX"}, {"id": "glm-5.2"}]
    });
    let ids = parse_response(&body);
    assert_eq!(ids.len(), 2, "dedup case-insensitive");
    assert!(ids.contains(&"qwen3.7-max".to_string()));
}

#[test]
fn test_parse_drops_blank_ids() {
    let body: Value = serde_json::json!({
        "data": [{"id": "  "}, {"object": "model"}, {"id": "glm-5.2"}]
    });
    let ids = parse_response(&body);
    assert_eq!(ids, vec!["glm-5.2"]);
}

#[test]
fn test_parse_empty_without_data() {
    let body: Value = serde_json::json!({"object": "list"});
    assert!(parse_response(&body).is_empty());
}

#[test]
fn test_parse_sorts_longest_id() {
    let body: Value = serde_json::json!({
        "data": [{"id": "qwen3"}, {"id": "qwen3.7-max"}, {"id": "glm"}]
    });
    let ids = parse_response(&body);
    // Longest first so the substring match prefers the most specific.
    assert_eq!(ids[0], "qwen3.7-max");
}

#[test]
fn test_parse_windows_provider_shapes() {
    let body: Value = serde_json::json!({
        "data": [
            {"id": "Qwen3.7-Max", "max_model_len": 1000000},
            {"id": "openrouter/model", "context_length": 200000},
            {"id": "local-ollama", "context_window": 32768},
            {"id": "legacy-a", "max_context_length": 65536},
            {"id": "legacy-b", "max_input_tokens": 8192},
            {"id": "QWEN3.7-MAX", "max_model_len": 1},
            {"id": "no-window", "object": "model"},
        ]
    });
    let windows = parse_model_windows(&body);
    assert_eq!(windows.get("qwen3.7-max"), Some(&1_000_000));
    assert_eq!(windows.get("openrouter/model"), Some(&200_000));
    assert_eq!(windows.get("local-ollama"), Some(&32_768));
    assert_eq!(windows.get("legacy-a"), Some(&65_536));
    assert_eq!(windows.get("legacy-b"), Some(&8_192));
    assert!(!windows.contains_key("no-window"));
}

#[test]
fn test_parse_windows_priority_order() {
    let body: Value = serde_json::json!({
        "data": [
            {
                "id": "both",
                "context_length": 262144,
                "max_model_len": 131072,
                "context_window": 65536,
            },
            {
                "id": "second",
                "max_model_len": 131072,
                "context_window": 65536,
            },
        ]
    });
    let windows = parse_model_windows(&body);
    assert_eq!(windows.get("both"), Some(&262_144));
    assert_eq!(windows.get("second"), Some(&131_072));
}

#[test]
fn test_parse_windows_ignores_invalid() {
    let body: Value = serde_json::json!({
        "data": [
            {"id": "zero", "context_length": 0},
            {"id": "negative", "context_length": -5},
            {"id": "text", "context_length": "131072"},
            {"id": "overflow", "context_length": 5_000_000_000u64},
            {"id": "fallback", "context_length": 0, "max_model_len": 4096},
            {"id": "  "},
            {"context_length": 1024},
        ]
    });
    let windows = parse_model_windows(&body);
    assert_eq!(windows.len(), 1);
    assert_eq!(windows.get("fallback"), Some(&4096));
}

#[test]
fn test_parse_windows_empty() {
    let body: Value = serde_json::json!({"object": "list"});
    assert!(parse_model_windows(&body).is_empty());
}
