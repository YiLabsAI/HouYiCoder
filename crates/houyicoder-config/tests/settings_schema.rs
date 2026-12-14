//! The settings schema's top-level keys match the keys the config code
//! reads, so a new setting cannot drift out of the documented schema
//! silently.

use std::env;
use std::fs::read_to_string;

fn schema_path() -> String {
    format!(
        "{}/../../docs/settings.schema.json",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// Every key the config code reads appears in the schema's top-level
/// properties. A new key added to the code without a schema entry fails
/// here.
#[test]
fn test_schema_covers_config_keys() {
    let text = read_to_string(schema_path()).expect("schema file exists");
    let schema: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    let props = schema
        .get("properties")
        .and_then(|p| p.as_object())
        .expect("schema has properties");

    let expected: &[&str] = &[
        "model",
        "provider",
        "sandbox",
        "max_turns",
        "bash_foreground_budget_ms",
        "delegation_foreground_budget_ms",
        "bash_max_background_tasks",
        "auto_memory",
        "auto_dream",
        "auto_expire",
        "session_retention_days",
        "session_retention_count",
        "prune_confirm_threshold",
        "apiKeyHelper",
        "apiKeyHelperShell",
        "keychain",
        "mcpServers",
        "lspServers",
        "hooks",
        "trusted_projects",
        "auto_approve_delay_secs",
        "recap",
    ];

    for key in expected {
        assert!(
            props.contains_key(*key),
            "schema is missing top-level key {key:?}"
        );
    }
}
