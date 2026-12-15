//! The name of the directory that holds one installation's own control files.
//! Every layer that composes or denies a control path derives the name here,
//! so the config stores, the permission store, and the execution fence agree
//! on one directory. An installation may rename or relocate the directory
//! through the environment; an override that is not one plain path component
//! is refused in favor of the default, so a stray slash cannot widen a deny
//! or redirect a store.

use std::env::var;
use std::path::Path;
use std::path::PathBuf;

/// The default directory name used when nothing overrides it.
pub const DEFAULT_CONFIG_DIR_NAME: &str = ".houyicoder";

/// The environment variable that overrides the directory name.
pub const ENV_CONFIG_DIR_NAME: &str = "HOUYICODER_CONFIG_DIR_NAME";

/// The environment variable that relocates the user configuration root. The
/// relocated root is an authority root whatever directory name it carries, so
/// the stores under it stay protected and denied.
pub const ENV_CONFIG_HOME: &str = "HOUYICODER_CONFIG_HOME";

/// The configured directory name, or the default when the override is absent
/// or not a single plain path component.
pub fn config_dir_name() -> String {
    resolve_dir_name(var(ENV_CONFIG_DIR_NAME).ok().as_deref())
}

/// The directory name of one root, honoring the environment override.
pub fn config_dir_under(root: &Path) -> PathBuf {
    root.join(config_dir_name())
}

/// The directory name a raw override value names, or the default when the
/// value is absent or not one plain path component.
fn resolve_dir_name(raw: Option<&str>) -> String {
    raw.and_then(plain_component)
        .unwrap_or_else(|| DEFAULT_CONFIG_DIR_NAME.to_string())
}

/// A candidate override as one plain component, or None when it names
/// something a path join cannot honor as a single directory below a root.
fn plain_component(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests;
