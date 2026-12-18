//! Written script detection: whether a command writes a file with a redirect
//! or heredoc and then runs that same file as a script, and whether any write
//! to the executed file came from a redirect without a literal heredoc body.

use houyicoder_api::shell::heredoc::strip_heredoc_bodies;

use crate::compound::split_compound;

use super::ShellCommand;
use super::interpreter::{runs_script_file, shell_interpreter};
use super::reader::is_literal_heredoc_cat;

/// Inspect whether the command writes a file and runs that same file as a
/// script, returning whether any write to the executed script came from a
/// redirect without a heredoc operator on the same clause.
pub(super) fn written_script_state(content: &str, commands: &[ShellCommand]) -> Option<bool> {
    let stripped = strip_heredoc_bodies(content);
    let written = written_targets(&stripped);
    if written.is_empty() {
        return None;
    }
    let is_executed = |target: &str| {
        let name = base_name(target);
        commands.iter().any(|command| {
            base_name(command.program()) == name
                || (shell_interpreter(command.program())
                    && read_targets(&stripped).iter().any(|t| base_name(t) == name))
                || (runs_script_file(command)
                    && script_operands(command)
                        .into_iter()
                        .any(|op| base_name(&op) == name))
        })
    };
    let mut ran_written = false;
    let mut non_heredoc = false;
    for segment in split_compound(&stripped) {
        let from_heredoc = is_literal_heredoc_cat(&segment);
        for target in written_targets(&segment) {
            if is_executed(&target) {
                ran_written = true;
                non_heredoc |= !from_heredoc;
            }
        }
    }
    ran_written.then_some(non_heredoc)
}

/// The base name of a path, so a redirect target and a script operand compare
/// equal regardless of the directory each is spelled through.
fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .trim_matches(|c| c == '"' || c == '\'')
}

/// The files a command writes with a redirect (the word after > or >>, or the
/// text glued to it). A heredoc operator line carries its target the same way.
fn written_targets(content: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'>' {
            let mut j = i + 1;
            if j < bytes.len() && bytes[j] == b'>' {
                j += 1;
            }
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            let start = j;
            while j < bytes.len()
                && !bytes[j].is_ascii_whitespace()
                && !matches!(bytes[j], b';' | b'&' | b'|' | b'<' | b'>')
            {
                j += 1;
            }
            if j > start {
                targets.push(content[start..j].to_string());
            }
            i = j;
            continue;
        }
        i += 1;
    }
    targets
}

/// The files a command reads with an input redirect (the word after <). A shell
/// that reads a written script this way has no operand naming it, so the
/// redirect target is how the file reaches the interpreter.
fn read_targets(content: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' && !(i + 1 < bytes.len() && bytes[i + 1] == b'<') {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            let start = j;
            while j < bytes.len()
                && !bytes[j].is_ascii_whitespace()
                && !matches!(bytes[j], b';' | b'&' | b'|' | b'<' | b'>')
            {
                j += 1;
            }
            if j > start {
                targets.push(content[start..j].to_string());
            }
            i = j;
            continue;
        }
        i += 1;
    }
    targets
}

/// The script file an interpreter invocation runs: the first non-option,
/// non-heredoc operand. The words after it are the script's own arguments, not
/// further scripts, so they are not returned.
fn script_operands(command: &ShellCommand) -> Vec<String> {
    command
        .args()
        .iter()
        .find(|w| !w.starts_with('-') && !w.starts_with("<<") && !w.is_empty())
        .map(|w| vec![w.clone()])
        .unwrap_or_default()
}
