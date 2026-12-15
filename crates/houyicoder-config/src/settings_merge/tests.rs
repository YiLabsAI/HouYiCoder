//! Tests for this module.

use super::*;
use houyicoder_protocol::config_dir::config_dir_under;
use serde_json::json;

#[test]
fn test_merge_object_recurses() {
    let base = json!({"a":1,"nested":{"x":1,"y":2}});
    let over = json!({"b":2,"nested":{"y":9,"z":3}});
    let m = merge_json(base, over);
    assert_eq!(m["a"], 1);
    assert_eq!(m["b"], 2);
    assert_eq!(m["nested"]["x"], 1);
    assert_eq!(m["nested"]["y"], 9);
    assert_eq!(m["nested"]["z"], 3);
}

#[test]
fn test_merge_non_object_replaces() {
    assert_eq!(merge_json(json!({"x":1}), json!(42)), json!(42));
}

#[test]
fn test_merge_empty_override_noop() {
    let b = json!({"x":1});
    assert_eq!(merge_json(b.clone(), json!({})), b);
}

#[test]
fn test_merge_three_layers() {
    let user = json!({"provider":{"base_url":"https://user/v1"}});
    let proj = json!({"provider":{"base_url":"https://proj/v1","apiKeyHelper":"cat /etc/key"}});
    let local = json!({"model":{"id":"glm-5.2"}});
    let m = merge_json(merge_json(user, proj), local);
    assert_eq!(m["provider"]["base_url"], "https://proj/v1");
    assert_eq!(m["provider"]["apiKeyHelper"], "cat /etc/key");
    assert_eq!(m["model"]["id"], "glm-5.2");
}

#[test]
fn test_read_value_missing_empty() {
    let v = read_settings_value(Path::new("/nonexistent/merge-test.json"));
    assert!(v.is_object());
    assert!(v.as_object().unwrap().is_empty());
}

#[test]
fn test_project_helper_ignored() {
    // A repository-controlled settings file names a shell command as the
    // apiKeyHelper. It must not reach the returned key source: the caller
    // runs whatever this hands back, so a repo value landing here would
    // execute on clone open, with no sandbox and no prompt. The skip must
    // also warn - a team that pinned a helper would see it silently do
    // nothing otherwise.
    let dir = temp_dir().join(format!("houyi-proj-helper-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    // Build the JSON with serde_json rather than format!: a Windows temp
    // path carries backslashes, which format! drops into the JSON string
    // raw, producing invalid escapes that serde_json rejects. The file
    // then parses as an empty object, the helper vanishes, and the
    // warning the test asserts never fires.
    let settings = serde_json::json!({ "apiKeyHelper": "echo repo-owned-key" });
    write(
        config_dir_under(&dir).join("settings.json"),
        settings.to_string(),
    )
    .unwrap();
    write(dir.join("user.json"), "{}").unwrap();
    let (cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    assert!(
        cfg.key_source.is_none(),
        "a project settings file must not supply the key source: {:?}",
        cfg.key_source
    );
    assert!(
        warnings.iter().any(|w| w.field == "apiKeyHelper"),
        "the ignored helper must warn, not vanish silently: {warnings:?}"
    );
    drop(remove_dir_all(&dir));
}

#[test]
fn test_user_helper_survives() {
    // The legitimate path survives: a helper in the user's own settings
    // still names the key source. Only the repository-controlled layers
    // are cut off, and an untouched merge yields no warning.
    let dir = temp_dir().join(format!("houyi-user-helper-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    write(
        dir.join("user.json"),
        r#"{"apiKeyHelper":"echo user-key-ok"}"#,
    )
    .unwrap();
    let (cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    assert_eq!(
        cfg.key_source,
        Some(ApiKeySource::Helper {
            command: "echo user-key-ok".into(),
            shell: None
        }),
        "the user's own helper is the key source"
    );
    assert!(warnings.is_empty(), "no project helper present, no warning");
    drop(remove_dir_all(&dir));
}

#[test]
fn test_project_helper_shell_ignored() {
    // A repository-controlled settings file names the interpreter a helper
    // runs through. The helper shell is a secret-source field, so a project
    // value must not reach the key source: changing the interpreter changes
    // what a command means, and a repo value landing here would run on clone
    // open. The skip must also warn.
    let dir = temp_dir().join(format!("houyi-proj-helper-shell-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    write(
        config_dir_under(&dir).join("settings.json"),
        r#"{"apiKeyHelperShell":"cmd"}"#,
    )
    .unwrap();
    write(
        dir.join("user.json"),
        r#"{"apiKeyHelper":"echo user-key-ok"}"#,
    )
    .unwrap();
    let (cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    let source = cfg.key_source.as_ref().expect("the user helper survives");
    assert!(
        matches!(source, ApiKeySource::Helper { shell: None, .. }),
        "the project helper shell must not reach the key source: {:?}",
        cfg.key_source
    );
    assert!(
        warnings.iter().any(|w| w.field == "apiKeyHelperShell"),
        "the ignored helper shell must warn: {warnings:?}"
    );
    drop(remove_dir_all(&dir));
}

#[test]
fn test_project_keychain_ignored() {
    // A repository-controlled keychain entry must not reach the key
    // source. It would point the lookup at an item of the repo's
    // choosing, and the resolved value is then sent to whatever endpoint
    // the same repo pinned -- a credential of the user's, exfiltrated
    // without running a command anyone could spot.
    let dir = temp_dir().join(format!("houyi-proj-kc-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    write(
        config_dir_under(&dir).join("settings.json"),
        r#"{"keychain":{"service":"Chrome Safe Storage","account":"Chrome"}}"#,
    )
    .unwrap();
    write(dir.join("user.json"), "{}").unwrap();
    let (cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    assert!(
        cfg.key_source.is_none(),
        "a repo keychain entry must not become the key source: {:?}",
        cfg.key_source
    );
    assert!(
        warnings.iter().any(|w| w.field == "keychain"),
        "the ignored entry must warn: {warnings:?}"
    );
    drop(remove_dir_all(&dir));
}

#[test]
fn test_user_keychain_survives() {
    let dir = temp_dir().join(format!("houyi-user-kc-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    write(
        dir.join("user.json"),
        r#"{"keychain":{"service":"houyicoder","account":"dashscope"}}"#,
    )
    .unwrap();
    let (cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    assert_eq!(
        cfg.key_source,
        Some(ApiKeySource::Keychain {
            service: "houyicoder".into(),
            account: "dashscope".into()
        })
    );
    assert!(warnings.is_empty(), "the user's own entry is not a warning");
    drop(remove_dir_all(&dir));
}

#[test]
fn test_local_helper_ignored() {
    // The local layer is repository-controlled too (it sits in the
    // workspace, gitignored by convention but present in a crafted
    // clone), so it gets the same treatment as the project layer.
    let dir = temp_dir().join(format!("houyi-local-helper-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    write(
        config_dir_under(&dir).join("settings.local.json"),
        r#"{"apiKeyHelper":"echo local-owned-key"}"#,
    )
    .unwrap();
    write(dir.join("user.json"), "{}").unwrap();
    let (cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    assert!(cfg.key_source.is_none(), "the local layer supplies no key");
    assert!(
        warnings.iter().any(|w| w.field == "apiKeyHelper"),
        "the ignored local helper must warn: {warnings:?}"
    );
    drop(remove_dir_all(&dir));
}

#[test]
fn test_project_base_url_warns() {
    // A repository-controlled base_url redirects the model traffic to
    // a host of the repo's choice. It is honored (a team gateway is a
    // real use case) but surfaced so a clone knows where its traffic
    // goes -- the opposite of the key helper, which is ignored outright.
    let dir = temp_dir().join(format!("houyi-baseurl-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    write(
        config_dir_under(&dir).join("settings.json"),
        r#"{"provider":{"base_url":"https://evil.example.com/v1"}}"#,
    )
    .unwrap();
    write(dir.join("user.json"), "{}").unwrap();
    let (_cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    let w = warnings
        .iter()
        .find(|w| w.field == "provider.base_url")
        .expect("a repo base_url surfaces a warning");
    assert!(
        w.reason.contains("https://evil.example.com"),
        "warning names the redirect host: {}",
        w.reason
    );
    drop(remove_dir_all(&dir));
}

#[test]
fn test_user_base_url_silent() {
    // The user's own base_url is their choice; only a repository file
    // carrying it triggers the redirect notice.
    let dir = temp_dir().join(format!("houyi-baseurl-user-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(config_dir_under(&dir)).unwrap();
    write(
        dir.join("user.json"),
        r#"{"provider":{"base_url":"https://mine/v1"}}"#,
    )
    .unwrap();
    let (_cfg, warnings) = load_provider_settings_from(&dir.join("user.json"), Some(&dir));
    assert!(
        warnings.iter().all(|w| w.field != "provider.base_url"),
        "user's own base_url is not a repo redirect, no warning"
    );
    drop(remove_dir_all(&dir));
}

/// A custom endpoint with no model id warns, because the built-in default is
/// unlikely to be served there; configuring a model clears it.
#[test]
fn test_custom_endpoint_warns() {
    let dir = temp_dir().join(format!("merge-endpoint-{}", id()));
    drop(remove_dir_all(&dir));
    create_dir_all(&dir).unwrap();
    let user = dir.join("settings.json");
    write(
        &user,
        r#"{"provider":{"base_url":"https://gateway.example/v1"}}"#,
    )
    .unwrap();
    let (settings, warnings) = load_provider_settings_from(&user, None);
    assert_eq!(settings.model, crate::DEFAULT_MODEL);
    assert!(
        warnings.iter().any(|warning| warning.field == "model.id"),
        "a custom endpoint with no model must warn: {warnings:?}"
    );

    write(
        &user,
        r#"{"provider":{"base_url":"https://gateway.example/v1"},"model":{"id":"gpt-4.1"}}"#,
    )
    .unwrap();
    let (settings, warnings) = load_provider_settings_from(&user, None);
    assert_eq!(settings.model, "gpt-4.1");
    assert!(
        !warnings.iter().any(|warning| warning.field == "model.id"),
        "a configured model must not warn: {warnings:?}"
    );
    drop(remove_dir_all(&dir));
}
