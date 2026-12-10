//! Auto-approve countdown setting (auto_approve_delay_secs), read from
//! settings.json.
//!
//! The glance level lets an approval card count itself down and resolve, so
//! the countdown length is a durable preference: a session that reloads the
//! file arms the same delay. Zero disables the countdown, keeping every glance
//! card until a human answers.

use std::env;
use std::fs::read_to_string;
use std::path::Path;

use serde_json::Value;

use crate::ConfigWarning;
use crate::json_type_name;

/// Env var for the auto-approve countdown length, in seconds. When set it
/// takes priority over the settings file, so a host or unattended run can
/// tune or silence the countdown without a settings write. Zero disables the
/// countdown.
pub const ENV_AUTO_APPROVE_DELAY_SECS: &str = "HOUYICODER_AUTO_APPROVE_DELAY_SECS";

/// The countdown length in seconds, when neither the env var nor the settings
/// file names one. Five seconds is short enough to stay out of the way and
/// long enough to notice.
pub const DEFAULT_AUTO_APPROVE_DELAY_SECS: u64 = 5;

/// Read the auto-approve countdown for the running session: the env var, then
/// the settings file key, then the default. A malformed env value warns and
/// falls through to the file and then the default, so a typo in the variable
/// does not discard a valid file setting. A malformed file value warns and
/// falls through to the default.
pub fn load_auto_approve_delay(path: &Path) -> (u64, Vec<ConfigWarning>) {
    let (env_secs, env_warning) = env_delay();
    if let Some(secs) = env_secs {
        let mut warnings = Vec::new();
        warnings.extend(env_warning);
        return (secs, warnings);
    }
    let (declared, mut warnings) = read_auto_approve_delay(path);
    warnings.extend(env_warning);
    (
        declared.unwrap_or(DEFAULT_AUTO_APPROVE_DELAY_SECS),
        warnings,
    )
}

/// The env override for the countdown length. A set but malformed value warns
/// and yields None so the caller falls through to the file and then the
/// default, because arming either zero or the raw number would surprise an
/// operator who mistyped it.
fn env_delay() -> (Option<u64>, Option<ConfigWarning>) {
    match env::var(ENV_AUTO_APPROVE_DELAY_SECS) {
        Ok(raw) => parse_env_delay(&raw),
        Err(_) => (None, None),
    }
}

/// The env value parsed into a delay, or a warning when it is not a number of
/// seconds. Split from the environment read so the parse can be tested without
/// mutating process state.
fn parse_env_delay(raw: &str) -> (Option<u64>, Option<ConfigWarning>) {
    match raw.parse::<u64>() {
        Ok(secs) => (Some(secs), None),
        Err(_) => (
            None,
            Some(ConfigWarning {
                field: ENV_AUTO_APPROVE_DELAY_SECS.into(),
                reason: format!(
                    "expected a number of seconds, got {raw:?} — using {DEFAULT_AUTO_APPROVE_DELAY_SECS}"
                ),
            }),
        ),
    }
}

/// The settings-file read alone: the declared delay, or None when the file is
/// missing, unreadable, or carries no key. A declared but malformed value
/// warns and returns None so the caller falls through to the default. The
/// caller reads the env override before this, so this is the file layer only.
fn read_auto_approve_delay(path: &Path) -> (Option<u64>, Vec<ConfigWarning>) {
    let text = match read_to_string(path) {
        Ok(text) => text,
        Err(_) => return (None, Vec::new()),
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => {
            return (
                None,
                vec![ConfigWarning {
                    field: "<file>".into(),
                    reason: "settings.json is not valid JSON — using the default timer".into(),
                }],
            );
        }
    };
    match value.get("auto_approve_delay_secs") {
        None | Some(Value::Null) => (None, Vec::new()),
        Some(entry) => match entry.as_u64() {
            Some(secs) => (Some(secs), Vec::new()),
            None => (
                None,
                vec![ConfigWarning {
                    field: "auto_approve_delay_secs".into(),
                    reason: format!(
                        "expected a number of seconds, got {} — using {DEFAULT_AUTO_APPROVE_DELAY_SECS}",
                        json_type_name(entry)
                    ),
                }],
            ),
        },
    }
}

/// Write the countdown length into the settings file, touching no other field.
pub fn save_auto_approve_delay(path: &Path, secs: u64) -> Result<(), crate::SettingsWriteError> {
    crate::update_settings(
        path,
        |v| {
            if let Some(object) = v.as_object_mut() {
                object.insert("auto_approve_delay_secs".into(), secs.into());
            }
        },
        3,
    )
}

#[cfg(test)]
mod tests;
