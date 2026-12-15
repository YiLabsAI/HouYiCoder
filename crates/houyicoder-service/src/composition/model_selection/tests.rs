//! Tests for the model selection helper.

use super::*;
use houyicoder_protocol::config_dir::config_dir_under;
use houyicoder_protocol::frontend::model::ModelChoice;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::PathBuf;
use std::process::id;

fn temp_root(tag: &str) -> PathBuf {
    let root = temp_dir().join(format!("houyi-model-pick-{tag}-{}", id()));
    drop(remove_dir_all(&root));
    create_dir_all(&root).unwrap();
    root
}

/// The caller's --model beats a model id pinned by the workspace.
#[test]
fn test_named_model_wins() {
    let root = temp_root("named");
    let home = root.join("home");
    let workspace = root.join("ws");
    create_dir_all(config_dir_under(&workspace)).unwrap();
    create_dir_all(&home).unwrap();
    write(
        config_dir_under(&workspace).join("settings.json"),
        r#"{"model":{"id":"repo-model"}}"#,
    )
    .unwrap();

    let selection = resolve_selection(Some(&workspace), Some(&home), Some("gpt-4.1"));
    assert_eq!(selection.model, "gpt-4.1");
    assert!(
        matches!(selection.choice, ModelChoice::Explicit { .. }),
        "a named model is an explicit pick"
    );
    drop(remove_dir_all(&root));
}

/// With no flag, the workspace layer decides the model.
#[test]
fn test_workspace_layer_selects() {
    let root = temp_root("repo");
    let home = root.join("home");
    let workspace = root.join("ws");
    create_dir_all(config_dir_under(&workspace)).unwrap();
    create_dir_all(&home).unwrap();
    write(
        config_dir_under(&workspace).join("settings.json"),
        r#"{"model":{"id":"repo-model"}}"#,
    )
    .unwrap();

    let selection = resolve_selection(Some(&workspace), Some(&home), None);
    assert_eq!(selection.model, "repo-model");
    assert!(matches!(selection.choice, ModelChoice::Explicit { .. }));
    drop(remove_dir_all(&root));
}

/// With no flag and no configured id, the built-in default is a Default
/// pick rather than an explicit one.
#[test]
fn test_no_configuration_is_default() {
    let root = temp_root("default");
    let home = root.join("home");
    create_dir_all(&home).unwrap();

    let selection = resolve_selection(None, Some(&home), None);
    assert_eq!(selection.model, houyicoder_config::DEFAULT_MODEL);
    assert!(matches!(selection.choice, ModelChoice::Default));
    drop(remove_dir_all(&root));
}
