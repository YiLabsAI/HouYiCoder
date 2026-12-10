//! The git-discard consent classifier (CONSERVATIVE). This is the
//! asymmetric half of the two-gate design:
//!
//! - consent (this crate, git_discard_consent_word): CONSERVATIVE — only the
//!   clear-cut discard forms Ask. A false positive asks the user once
//!   (annoying but safe); a false negative runs silently (the snapshot
//!   trigger in core is the backstop). Stays conservative to avoid
//!   over-asking on branch switches.
//! - snapshot (core, agent::git_safety::git_snapshot_form): AGGRESSIVE — any
//!   git subcommand that MAY touch the working tree triggers a pre-run CoW
//!   snapshot.
//!   A false positive is one free snapshot (silent); a false negative is
//!   permanent data loss. The static matcher cannot tell a branch name from a
//!   file path, so the snapshot side treats any single-path checkout as a
//!   potential discard.
//!
//! The asymmetry is by design — the two gates have opposite cost profiles.
//! Layering forbids the permission crate from importing core's matcher
//! (permission depends on core, not vice versa), so this crate holds its own
//! conservative copy. The two stay in sync on the clear-cut forms via a
//! shared DRIFT_VECTOR duplicated in both crates' tests.

use houyicoder_api::tool::is_shell_tool;

use crate::pipeline::detection::git_prints_help;
use crate::shell::{ShellCommand, canonical_scan, long_option_matches};

/// The git subcommand word for a discard form, for session-scoped consent.
/// Returns None for a non-discard (a branch switch, an unstage, a stash save,
/// a normal push, a branch delete that Git itself guards).
///
/// args arrive as written. Their case carries meaning: -d and -D are two
/// different acts, and folding them together makes the guarded delete ask for
/// consent it does not need.
pub(crate) fn git_discard_consent_word(sub: &str, args: &[&str]) -> Option<&'static str> {
    let sub = sub.to_ascii_lowercase();
    let has = |flag: &str| args.contains(&flag);
    let non_flag_count = || {
        args.iter()
            .filter(|a| !a.starts_with('-') && **a != "--")
            .count()
    };
    let word = match sub.as_str() {
        "checkout" | "switch" => {
            if has("--") || has(".") || has("-f") || has("--force") || non_flag_count() > 1 {
                "checkout"
            } else {
                return None;
            }
        }
        "restore" => {
            let staged = has("--staged") || has("-s");
            let worktree = has("--worktree") || has("-w");
            if !staged || worktree {
                "restore"
            } else {
                return None; // staged-only: unstage, reversible by re-adding
            }
        }
        "clean" => {
            if !args.iter().any(|a| {
                *a == "--force" || (a.starts_with('-') && !a.starts_with("--") && a.contains('f'))
            }) {
                return None;
            }
            "clean"
        }
        "stash" => {
            let sub2 = args
                .iter()
                .find(|a| !a.starts_with('-'))
                .copied()
                .unwrap_or("");
            if matches!(sub2, "list" | "show" | "apply" | "branch") {
                return None;
            }
            "stash"
        }
        "branch" => {
            // A branch delete has two spellings and they are not the same act.
            // The lowercase one makes Git refuse to delete a branch holding
            // work that is not merged; the uppercase one deletes it anyway.
            // Only the forced spelling discards anything, so only it asks.
            // Force may also arrive beside the safe spelling, which makes the
            // safe spelling forced.
            let forced = has("-D") || has("-f") || has("--force");
            let deleting = has("-d") || has("--delete") || forced;
            if !deleting || !forced {
                return None;
            }
            "branch"
        }
        "push" => {
            // A push rewrites or deletes published remote refs when it forces,
            // mirrors every ref, prunes refs gone from the remote set, deletes
            // a named ref, or forces a single refspec with a leading plus or
            // deletes one with a leading colon. All of those destroy history a
            // plain push only appends to, so they take the same discard
            // handling and are never waived by a remembered plain push.
            let destructive = args.iter().any(|a| {
                // --force, --force-with-lease, and --force-if-includes all
                // share the prefix. The spelled prefix catches the long forms,
                // and a unique prefix such as --forc is read conservatively as a
                // force even though git itself rejects the ambiguous spelling:
                // a call that meant to force must never slip the floor.
                a.starts_with("--force")
                    || long_option_matches(a, "force")
                    || *a == "-f"
                    || long_option_matches(a, "mirror")
                    || long_option_matches(a, "prune")
                    || long_option_matches(a, "delete")
                    || *a == "-d"
                    // A clustered short flag such as -fu or -uf forces too: the
                    // f is not a word of its own, so the exact -f test misses it.
                    || (a.starts_with('-')
                        && !a.starts_with("--")
                        && (a[1..].contains('f') || a[1..].contains('d')))
                    || a.starts_with('+')
                    || a.starts_with(':')
            });
            if !destructive {
                return None;
            }
            "push"
        }
        _ => return None,
    };
    Some(word)
}

/// Detect git subcommands that warrant a human checkpoint: the
/// history-rewriting ones (commit / rebase / reset / tag) AND the
/// argument-aware discard forms.
/// These are neither destructive (recoverable via reflog) nor egress (local),
/// so they fall through the other gates and would otherwise silently Allow in
/// Auto. Returns the matched git subcommand word (for session-scoped consent)
/// or None. Closes the global-option / subshell / env-assignment bypasses
/// (git -C <dir> checkout ., (git checkout .), FOO=bar git checkout .) via
/// the canonical scan's git_subcommand. Core's snapshot trigger keeps its own
/// matcher, so the clear-cut forms are pinned by a drift vector both copies
/// share.
pub(crate) fn should_ask_before_git(tool_name: &str, content: &str) -> Option<&'static str> {
    collect_git_ask_subcommands(tool_name, content)
        .into_iter()
        .next()
}

/// Whether a git reset only restores paths in the index rather than moving the
/// branch pointer. A path list after -- is a path operation; without --, git
/// reads one positional as the target commit and two or more as a tree-ish
/// followed by the paths to restore. Flags that reset the working tree, or a
/// soft reset that only ever moves the pointer, are never a path unstage.
fn is_path_unstage(args: &[&str]) -> bool {
    if args.contains(&"--soft") {
        return false;
    }
    if args
        .iter()
        .any(|a| matches!(*a, "--hard" | "--merge" | "--keep"))
    {
        return false;
    }
    if let Some(at) = args.iter().position(|a| *a == "--")
        && args[at + 1..].iter().any(|a| !a.starts_with('-'))
    {
        return true;
    }
    args.iter().filter(|a| !a.starts_with('-')).count() >= 2
}

/// Every git checkpoint or discard subcommand present across all segments of a
/// shell command, in order of appearance.
///
/// The walk reads the canonical scan, so a git call wrapped in a timeout, a
/// loop, a substitution, or an interpreter's inline code is found where it
/// runs. Words are already decoded and quoting resolved, and the subcommand
/// keeps its case: git's branch delete has a safe spelling and a forced one,
/// and they differ only by the case of a single letter.
pub(crate) fn collect_git_ask_subcommands(tool_name: &str, content: &str) -> Vec<&'static str> {
    if !is_shell_tool(tool_name) {
        return Vec::new();
    }
    if content.is_empty() {
        return Vec::new();
    }
    let scan = canonical_scan(content);
    let mut subcommands = Vec::new();
    for command in scan.commands() {
        let Some((sub, args)) = command.git_subcommand() else {
            continue;
        };
        // A help request prints text and changes no ref or file, so it is not a
        // checkpoint. Read the args for the flag before the subcommand match so
        // git commit -h and git rebase --help stay reads.
        if git_prints_help(args) {
            continue;
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let sub_lower = sub.to_ascii_lowercase();
        let matched = match sub_lower.as_str() {
            "commit" => Some("commit"),
            "rebase" => Some("rebase"),
            "reset" => {
                if is_path_unstage(&args) {
                    None
                } else if args
                    .iter()
                    .take_while(|&&a| a != "--")
                    .any(|&a| matches!(a, "--hard" | "--merge" | "--keep"))
                {
                    Some("reset --hard")
                } else {
                    Some("reset")
                }
            }
            "tag" => Some("tag"),
            _ => git_discard_consent_word(&sub_lower, &args),
        };
        if let Some(word) = matched {
            subcommands.push(word);
        }
    }
    subcommands
}

/// Whether a git invocation sets, on its own command line, a configuration
/// value that renames the remote it talks to or the program that runs the
/// transfer. A -c or --config setting such as remote.origin.url=evil or
/// core.sshCommand=... points the call at a destination or transport the user
/// never configured, and the subcommand scan steps over the -c pair, so the
/// subcommand match alone cannot see it.
pub(crate) fn git_config_names_external_source(command: &ShellCommand) -> bool {
    let args = command.args();
    let mut index = 0;
    while index < args.len() {
        let word = args[index].as_str();
        let setting = if word == "-c" {
            index += 2;
            match args.get(index - 1) {
                Some(value) => value.as_str(),
                None => return false,
            }
        } else if let Some(glued) = word.strip_prefix("-c") {
            // A clustered -c is not valid for git, but a glued setting such as
            // -cfoo=bar is still a config override if it appears.
            if glued.is_empty() {
                index += 1;
                continue;
            }
            index += 1;
            glued
        } else if let Some(rest) = word.strip_prefix("--config=") {
            index += 1;
            rest
        } else if word == "--config" {
            index += 2;
            match args.get(index - 1) {
                Some(value) => value.as_str(),
                None => return false,
            }
        } else {
            index += 1;
            continue;
        };
        let key = setting
            .split('=')
            .next()
            .unwrap_or(setting)
            .to_ascii_lowercase();
        if key.starts_with("remote.")
            || key.starts_with("url.")
            || key == "core.sshcommand"
            || key == "core.gitproxy"
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests;
