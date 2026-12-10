use super::*;
use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process;

fn temp_settings(tag: &str, body: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("houyi-auto-approve-{tag}-{}", process::id()));
    fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("settings.json");
    let mut file = fs::File::create(&path).expect("settings file");
    file.write_all(body.as_bytes()).expect("write settings");
    path
}

#[test]
fn test_default_when_absent() {
    let path = temp_settings("absent", "{}");
    let (secs, warnings) = load_auto_approve_delay(&path);
    assert_eq!(secs, DEFAULT_AUTO_APPROVE_DELAY_SECS);
    assert!(warnings.is_empty());
    fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn test_reads_a_number() {
    let path = temp_settings("number", r#"{"auto_approve_delay_secs": 12}"#);
    let (secs, warnings) = load_auto_approve_delay(&path);
    assert_eq!(secs, 12);
    assert!(warnings.is_empty());
    fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn test_zero_is_off() {
    let path = temp_settings("zero", r#"{"auto_approve_delay_secs": 0}"#);
    let (secs, _) = load_auto_approve_delay(&path);
    assert_eq!(
        secs, 0,
        "zero disables the countdown, it is not the default"
    );
    fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn test_malformed_warns() {
    let path = temp_settings("bad", r#"{"auto_approve_delay_secs": "five"}"#);
    let (secs, warnings) = load_auto_approve_delay(&path);
    assert_eq!(secs, DEFAULT_AUTO_APPROVE_DELAY_SECS);
    assert_eq!(warnings.len(), 1);
    fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn test_save_round_trips() {
    let path = temp_settings("save", r#"{"other": true}"#);
    save_auto_approve_delay(&path, 15).expect("save");
    let (secs, _) = load_auto_approve_delay(&path);
    assert_eq!(secs, 15);
    let text = fs::read_to_string(&path).expect("read back");
    assert!(text.contains("\"other\": true"), "sibling fields survive");
    fs::remove_dir_all(path.parent().unwrap()).ok();
}

/// A numeric env value parses to a delay and no warning; a non-numeric one
/// yields no delay and a warning naming the env var, so the caller falls back
/// to the file or default rather than arming a mistyped value.
#[test]
fn test_env_delay_rejects_text() {
    let (secs, warning) = parse_env_delay("12");
    assert_eq!(secs, Some(12));
    assert!(warning.is_none());

    let (secs, warning) = parse_env_delay("soon");
    assert_eq!(secs, None, "a non-numeric env value yields no delay");
    let warning = warning.expect("a warning is produced");
    assert!(
        warning.field.contains(ENV_AUTO_APPROVE_DELAY_SECS),
        "the warning names the env var: {warning:?}"
    );
}
