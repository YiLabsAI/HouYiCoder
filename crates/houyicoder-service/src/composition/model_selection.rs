//! The model a session runs on, resolved once at assembly: the caller's
//! --model flag when given, else the merged settings layers for the
//! workspace. Every model-dependent component is built from this one
//! selection, so a repository that pins a model
//! and a user who names one cannot disagree about which model the session
//! runs. The /model pane catalog reads the user settings layer.

use houyicoder_config::{
    ConfigWarning, ModelSection, ModelSelection, load_model_section_merged_from, settings_path,
    settings_path_in,
};
use std::path::Path;

/// The selection a fresh session runs on.
pub(super) fn resolve_selection(
    workspace: Option<&Path>,
    home: Option<&Path>,
    named: Option<&str>,
) -> ModelSelection {
    match named {
        Some(id) => ModelSelection::explicit(id.to_string()),
        None => ModelSelection::from_section(&merged_section(workspace, home).0),
    }
}

/// The model section for a workspace from the merged settings layers, with
/// the user layer read from an injected home when a caller handed one (a
/// test or an alternate home) and from the process home otherwise.
pub(super) fn merged_section(
    workspace: Option<&Path>,
    home: Option<&Path>,
) -> (ModelSection, bool, Vec<ConfigWarning>) {
    let user_settings = home.map(settings_path_in).unwrap_or_else(settings_path);
    load_model_section_merged_from(&user_settings, workspace)
}

#[cfg(test)]
mod tests;
