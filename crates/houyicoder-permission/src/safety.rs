//! Bypass-immune safety checks. Certain paths are protected so strongly that
//! neither the current mode nor a stored consent can auto-allow a call that
//! touches them: the version-control directory, the control files under a
//! configuration directory, the instruction and startup files, and the memory
//! store. An instruction file or a memory store is only protected from being
//! rewritten, since a read of either decides nothing. The check is a coarse
//! text heuristic over the call's primary content string; a false negative is
//! caught by the protected-path resolved target and by the sandbox fence.

use serde_json::Value;

use houyicoder_api::sandbox::protected_path_hits;
use houyicoder_api::shell::heredoc::strip_quoted_heredoc_bodies;
use houyicoder_api::shell::interpreter::{is_interpreter_name, without_read_only_code};
use houyicoder_api::tool::is_shell_tool;

use crate::compound::{git_config_reads_only, is_readonly_compound, split_compound};
use crate::rule::{Effect, input_content};
use crate::shell::canonical_scan;

/// Whether a tool call touches a protected path. Returns Ask when the call's
/// primary content string names one of the bypass-immune paths; None
/// otherwise. It fires before the mode default and before a stored consent, so
/// neither the current mode nor an earlier answer silence it. A configuration
/// directory only protects the control paths under it, so session logs and
/// captured output do not escalate and a worktree checked out under it keeps
/// working.
pub fn safety_check(tool_name: &str, input: Option<&Value>) -> Option<Effect> {
    let content = input_content(tool_name, input);
    if content.is_empty() {
        return None;
    }
    let shell = is_shell_tool(tool_name);
    // Strip quoted heredoc bodies: a cat <<'EOF' body is literal text, so a
    // protected path (.git/, .bashrc, ...) appearing in it must not trip
    // this bypass-immune check. Unquoted heredoc bodies stay (bash expands
    // them).
    let content = if shell {
        strip_quoted_heredoc_bodies(&content)
    } else {
        content
    };
    let hits = protected_path_hits(&content);
    if hits.control || hits.startup {
        return Some(Effect::Ask);
    }
    if shell && writes_git_config(&content) {
        return Some(Effect::Ask);
    }
    // An instruction file or a memory store is protected from being
    // rewritten, which is how an approval would change every later decision.
    // Reading one decides nothing, so a command that only reads does not
    // escalate.
    if (hits.instruction || hits.memory) && !(shell && reads_only(&content)) {
        return Some(Effect::Ask);
    }
    None
}

/// Whether a shell command runs git config without an explicit read-only flag,
/// which writes repository or user git configuration even though the file path
/// does not appear on the command line.
pub(crate) fn writes_git_config(content: &str) -> bool {
    canonical_scan(content).commands().iter().any(|cmd| {
        cmd.git_subcommand().is_some_and(|(sub, args)| {
            sub.eq_ignore_ascii_case("config") && {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                !git_config_reads_only(&refs)
            }
        })
    })
}

/// Whether a shell command is one the read-only classifier statically
/// attests: no redirect, no substitution, no write option. An interpreter
/// whose inline body the read-only program proof attests also counts: a
/// python one-liner that only opens a file for reading decides nothing, so a
/// memory or instruction read through it does not escalate. An interpreter
/// run as a file, or one whose body the proof refuses, does not count.
fn reads_only(content: &str) -> bool {
    let segments = split_compound(content);
    let refs: Vec<&str> = segments.iter().map(String::as_str).collect();
    if refs.is_empty() {
        return false;
    }
    if is_readonly_compound(&refs) {
        return true;
    }
    // The read-only classifier does not admit an interpreter by name, so an
    // inline one-liner is proven per segment here instead. Each segment must be
    // read-only on its own: either a literal directory move or a plain read the
    // classifier accepts (a leading cd, a grep, an echo), or an interpreter
    // whose attested inline body carries no trailing operator. Judging each
    // segment separately lets a real command shaped cd somewhere && python3 -c
    // read only, where a whole-compound check rejected it the moment cd was
    // not an interpreter.
    refs.iter().all(|segment| {
        if is_readonly_compound(&[segment]) {
            return true;
        }
        let first = segment.split_whitespace().next().unwrap_or("");
        is_interpreter_name(first) && verified_inline_body(segment)
    })
}

/// Whether an interpreter segment carries an inline body or a quoted heredoc
/// body that the read-only program proof attests, with nothing else in the
/// segment that could act on its own. The proof replaces the body with a no-op
/// token, so a segment whose text changes had a body it verified; a segment it
/// returns unchanged runs a file, which it did not attest. The remaining text
/// after the replacement must carry no redirect, substitution, pipe, or list
/// separator: those run something the body proof never judged, so a writing
/// redirect after an attested read is not a plain read.
pub(crate) fn verified_inline_body(segment: &str) -> bool {
    let Some(stripped) = without_read_only_code(segment) else {
        return false;
    };
    stripped != segment
        && !stripped.contains(['>', '<', '`', ';', '|', '&'])
        && !stripped.contains("$(")
}

/// Whether a string names a protected path, case-insensitively. Split out
/// from safety_check so the same judgement can be applied to a path resolved
/// to the file it actually names, and to the segments of a shell command the
/// caller has already classified for reading.
pub(crate) fn marker_hit(content: &str) -> bool {
    protected_path_hits(content).any()
}

#[cfg(test)]
mod tests;
