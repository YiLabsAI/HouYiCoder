//! Bypass-immune safety checks. Certain paths are protected so strongly that
//! neither the current mode nor a stored consent can auto-allow a call that
//! touches them: the version-control directory, the control files under a
//! configuration directory, the instruction and startup files, and the memory
//! store. An instruction file or a memory store is only protected from being
//! rewritten, since a read of either decides nothing. The check is a coarse
//! text heuristic over the call's primary content string; a false negative is
//! caught by the protected-path resolved target and by the sandbox fence.

use serde_json::Value;

use houyicoder_api::sandbox::AuthorityRoots;
use houyicoder_api::sandbox::protected_path_hits_in;
use houyicoder_api::shell::heredoc::strip_quoted_heredoc_bodies;
use houyicoder_api::shell::interpreter::{is_interpreter_name, without_read_only_code};
use houyicoder_api::tool::is_shell_tool;

use crate::compound::{
    TempCwd, chain_links, first_words, git_config_reads_only, is_readonly_compound, split_compound,
};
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
    safety_check_in(tool_name, input, None)
}

/// The same check with the authority roots a configuration-directory mention
/// must land under. A caller that has a fence passes its roots so a scratch
/// fixture named like the directory is not a control path.
pub fn safety_check_in(
    tool_name: &str,
    input: Option<&Value>,
    roots: Option<&AuthorityRoots>,
) -> Option<Effect> {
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
    let hits = protected_path_hits_in(&content, roots);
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
///
/// A git config setting that names no global scope edits the nearest
/// repository. When the walk proves the command runs inside the session
/// scratch directory, that repository is a throwaway temp repo, so a local
/// user-name or user-email setting there is not a change to the workspace
/// config. The scratch waiver is tight: any global, system, or explicit-file
/// scope, any transport, credential, or remote-url key, or any config the walk
/// cannot place keeps the write.
pub(crate) fn writes_git_config(content: &str) -> bool {
    let mut cwd = TempCwd::Outside;
    let mut literal_temp = false;
    for link in chain_links(content) {
        cwd = cwd.advance(&link);
        // A cd resets the literal-temp state each time it runs: the waiver
        // tracks where the walk currently sits, not where it once visited, so a
        // later cd to the workspace clears it and the workspace config stays
        // guarded. A non-cd step carries the state forward.
        if cwd_changes_dir(&link.text) {
            literal_temp = cd_into_literal_temp_root(&link.text);
        }
        let Some((sub, args)) = git_subcommand_in(&link.text) else {
            continue;
        };
        if !sub.eq_ignore_ascii_case("config") {
            continue;
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        if git_config_reads_only(&refs) {
            continue;
        }
        let scratch = matches!(cwd, TempCwd::Inside(_)) || literal_temp;
        if scratch && sets_scratch_identity(&refs) {
            continue;
        }
        return true;
    }
    false
}

/// Whether a step changes the working directory. Any cd resets the literal-temp
/// tracking in the git-config walk, so the waiver follows where the walk sits.
fn cwd_changes_dir(step: &str) -> bool {
    first_words(step).first().map(String::as_str) == Some("cd")
}

/// Whether a cd step changes into a literal temporary root, which is a scratch
/// location the session owns even when spelled as a shared path. The walk keeps
/// these outside for write destinations the kernel fence does not bound, but a
/// local git identity written in a throwaway repo there touches nothing else.
fn cd_into_literal_temp_root(step: &str) -> bool {
    let words = first_words(step);
    if words.first().map(String::as_str) != Some("cd") {
        return false;
    }
    let Some(target) = words.iter().skip(1).find(|word| !word.starts_with('-')) else {
        return false;
    };
    let target = target.trim_matches(['\'', '"']);
    target == "$TMPDIR"
        || target == "${TMPDIR}"
        || target.starts_with("$TMPDIR/")
        || target.starts_with("${TMPDIR}/")
        || target == "/tmp"
        || target.starts_with("/tmp/")
}

/// The git subcommand and arguments of the first git call in a step, if the
/// step runs git. Mirrors the scanner's subcommand extraction so a step's
/// config write is read the same way whether it stands alone or follows a cd.
fn git_subcommand_in(step: &str) -> Option<(String, Vec<String>)> {
    canonical_scan(step).commands().iter().find_map(|command| {
        command
            .git_subcommand()
            .map(|(sub, args)| (sub.to_string(), args.to_vec()))
    })
}

/// Whether a git config write only sets a local user identity and names no
/// scope, transport, credential, or remote-url key. Such a setting touches
/// nothing but the repository it runs in, so a scratch temp repo absorbs it.
fn sets_scratch_identity(args: &[&str]) -> bool {
    // A global, system, or explicit-file scope reaches configuration outside
    // the working tree, so it is never scratch-local.
    for arg in args {
        let arg = *arg;
        let bare = arg.strip_prefix('-').unwrap_or(arg);
        if arg == "--global"
            || arg == "--system"
            || arg == "--file"
            || arg == "-f"
            || arg.starts_with("--file=")
            || arg.starts_with("--blob=")
        {
            return false;
        }
        // A short cluster can carry e (edit) or f (file); both reach out.
        if !arg.starts_with("--")
            && !bare.is_empty()
            && bare.starts_with(|c: char| c.is_ascii_alphabetic())
            && arg.starts_with('-')
            && (bare.contains('e') || bare.contains('f'))
        {
            return false;
        }
    }
    // The key is the first positional word. Only a user identity is tolerable:
    // anything naming a transport, credential, or remote url can point a later
    // command at an external source.
    let key = args.iter().find(|arg| !arg.starts_with('-'));
    let Some(key) = key else {
        return false;
    };
    let lower = key.to_ascii_lowercase();
    matches!(lower.as_str(), "user.name" | "user.email")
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
    protected_path_hits_in(content, None).any()
}

/// The resolved-target variant: the version-control directory, the startup
/// files, and the skill and snapshot directories escalate anywhere; a
/// configuration-directory control file escalates only under an authority
/// root.
pub(crate) fn marker_hit_in(content: &str, roots: &AuthorityRoots) -> bool {
    protected_path_hits_in(content, Some(roots)).any()
}

#[cfg(test)]
mod tests;
