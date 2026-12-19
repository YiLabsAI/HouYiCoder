//! Classify a bash command into the family whose successful verbose output
//! may be reduced to a compact summary at context assembly.
//!
//! The classifier reuses the stage splitter, environment-prefix stripping,
//! directory-change check, and sed display check that the failure rule uses,
//! so a command is read one way for its exit verdict and the same way for its
//! output family. Pipelines are refused: the output belongs to the last pipe
//! stage, not to the first command word.

use super::bash_command::{
    has_top_level_pipe, simple_command_word, split_top_level_stages, strip_env_prefix,
};
use super::failure::{has_background_ampersand, is_one_literal_cd, sed_display_only};

/// The command families whose successful verbose output can be summarized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandFamily {
    /// Build, test, lint, and check commands.
    Verification,
    /// Read-only commands that retrieve file or history slices.
    Retrieval,
}

/// The family of a command's effective stage, or None when the command is
/// outside both families or cannot be classified with confidence.
///
/// Leading literal cd and export stages are skipped, and a leading env wrapper
/// and environment assignments are stripped from the effective stage, so a
/// build run after a directory change is classified by the command that ran.
/// A pipeline, a background command, an unbalanced quote, or a non-simple
/// stage yields None. Sed counts as retrieval only when its script is
/// display-only, and git counts only for log, diff, and show.
pub fn command_family(command: &str) -> Option<CommandFamily> {
    let stage = effective_stage(command)?;
    let word = file_name(simple_command_word(stage)?);
    let tokens: Vec<&str> = stage.split_whitespace().collect();
    match word {
        "cargo" => matches!(
            tokens.get(1).copied(),
            Some("test" | "check" | "clippy" | "build" | "bench")
        )
        .then_some(CommandFamily::Verification),
        "make" | "pytest" => Some(CommandFamily::Verification),
        "npm" | "pnpm" | "yarn" => node_family(&tokens),
        "go" => (tokens.get(1).copied() == Some("test")).then_some(CommandFamily::Verification),
        "python" | "python3" => python_check_script(&tokens).then_some(CommandFamily::Verification),
        "sed" => sed_display_only(stage).then_some(CommandFamily::Retrieval),
        "grep" | "rg" | "cat" => Some(CommandFamily::Retrieval),
        "git" => matches!(git_subcommand(&tokens), Some("log" | "diff" | "show"))
            .then_some(CommandFamily::Retrieval),
        _ => None,
    }
}

/// The single stage whose command word classifies the call: the last stage in
/// a chain whose earlier stages are cd or export wrappers, with env wrappers
/// stripped.
fn effective_stage(command: &str) -> Option<&str> {
    let trimmed = command.trim();
    if trimmed.is_empty() || has_top_level_pipe(trimmed) || has_background_ampersand(trimmed) {
        return None;
    }
    let stages = split_top_level_stages(trimmed)?;
    let (last, leading) = stages.split_last()?;
    if !leading.iter().all(|stage| is_wrapper_stage(stage.trim())) {
        return None;
    }
    let stage = unwrap_env_wrapper(last.trim())?;
    (!stage.is_empty()).then_some(stage)
}

/// Whether a leading chain stage is a directory change or export wrapper
/// whose output carries no command result of its own.
fn is_wrapper_stage(stage: &str) -> bool {
    if is_one_literal_cd(stage) {
        return true;
    }
    let word = stage.split_whitespace().next().unwrap_or("");
    file_name(word) == "export"
}

/// Strip env wrappers and environment assignments to reach the command that
/// runs under them. A bare env with no command prints the environment, so it
/// names no command family.
fn unwrap_env_wrapper(stage: &str) -> Option<&str> {
    let mut current = stage;
    loop {
        let trimmed = strip_env_prefix(current);
        if trimmed.is_empty() {
            return None;
        }
        let word = trimmed.split_whitespace().next()?;
        if file_name(word) != "env" {
            return Some(trimmed);
        }
        let rest = trimmed[word.len()..].trim_start();
        let rest = skip_env_options(rest)?;
        let rest = strip_env_prefix(rest);
        if rest.is_empty() {
            return None;
        }
        current = rest;
    }
}

/// Skip env options up to the first word of the wrapped command. Options that
/// take a value consume the following word; a bare dash and assignments stop
/// the scan.
fn skip_env_options(mut rest: &str) -> Option<&str> {
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Some(rest);
        }
        let token = rest.split_whitespace().next()?;
        match token {
            "--" => return Some(rest[token.len()..].trim_start()),
            "-u" | "-C" | "-S" | "--unset" | "--chdir" => {
                let after = rest[token.len()..].trim_start();
                let value = after.split_whitespace().next()?;
                rest = &after[value.len()..];
            }
            option if option.starts_with('-') && option != "-" => {
                rest = &rest[token.len()..];
            }
            _ => return Some(rest),
        }
    }
}

/// The node package manager family: test, build, and lint, either directly or
/// after run.
fn node_family(tokens: &[&str]) -> Option<CommandFamily> {
    let script = match tokens.get(1).copied() {
        Some("run") => tokens.get(2).copied(),
        other => other,
    };
    matches!(script, Some("test" | "build" | "lint")).then_some(CommandFamily::Verification)
}

/// Whether python runs a test or check script or module. A command expression
/// passed with dash-c is opaque, so it is not classified.
fn python_check_script(tokens: &[&str]) -> bool {
    let mut index = 1;
    while let Some(token) = tokens.get(index).copied() {
        if token == "-m" {
            return tokens
                .get(index + 1)
                .is_some_and(|name| is_check_name(name));
        }
        if token == "-c" {
            return false;
        }
        if token.starts_with('-') {
            index += 1;
            continue;
        }
        return is_check_name(token);
    }
    false
}

/// Whether a script path or module name names a test or check.
fn is_check_name(token: &str) -> bool {
    let name = file_name(token).to_ascii_lowercase();
    name.contains("test") || name.contains("check")
}

/// The git subcommand after global options. Options that take a value skip
/// the following word so a directory path is not read as the subcommand.
fn git_subcommand<'a>(tokens: &[&'a str]) -> Option<&'a str> {
    let mut index = 1;
    while let Some(token) = tokens.get(index).copied() {
        if matches!(
            token,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
        ) {
            index += 2;
            continue;
        }
        if token.starts_with('-') {
            index += 1;
            continue;
        }
        return Some(token);
    }
    None
}

/// The file name of a command token given by path.
fn file_name(token: &str) -> &str {
    token.rsplit('/').next().unwrap_or(token)
}

#[cfg(test)]
mod tests;
