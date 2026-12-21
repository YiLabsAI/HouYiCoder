//! The git-discard consent classifier (CONSERVATIVE). This is the
//! asymmetric half of the two-gate design:
//!
//! - consent (this crate, git_discard_consent_word): CONSERVATIVE — only the
//!   clear-cut discard forms Ask. A false positive asks the user once
//!   (annoying but safe); a false negative runs silently (the snapshot
//!   trigger in the tools crate is the backstop). Stays conservative to
//!   avoid over-asking on branch switches.
//! - snapshot (tools crate, snapshot::git_safety::git_snapshot_form):
//!   AGGRESSIVE — any git subcommand that MAY touch the working tree triggers
//!   a pre-run CoW snapshot.
//!   A false positive is one free snapshot (silent); a false negative is
//!   permanent data loss. The static matcher cannot tell a branch name from a
//!   file path, so the snapshot side treats any single-path checkout as a
//!   potential discard.
//!
//! The asymmetry is by design — the two gates have opposite cost profiles.
//! Layering forbids the permission crate from importing the tools matcher
//! because permission sits below tools and depends only on api, protocol, and
//! async, so this crate holds its own conservative copy. The two stay in sync
//! on the clear-cut forms via a shared DRIFT_VECTOR duplicated in both crates'
//! tests.

use houyicoder_api::path::join_host_path;
use houyicoder_api::sandbox::normalize_tool_path;
use houyicoder_api::tool::is_shell_tool;
use std::path::Path;

use crate::compound::{is_env_assignment, shell_word_spans, split_compound};
use crate::pipeline::detection::git_prints_help;
use crate::shell::{
    ShellCommand, Stage, canonical_scan, decode_word, long_option_matches, stage_program,
};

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

/// Whether a git call points its repository or its helper programs somewhere
/// other than the session boundary, so the configured remote it names is not
/// the one the user trusts.
///
/// The global options below change what the call acts on before any subcommand
/// word is read: -C and --git-dir and --work-tree run git in another repository
/// whose own origin may name any host, and --exec-path runs a program the user
/// never chose. git_subcommand steps over each of these to reach the subcommand,
/// so a scan that only reads the subcommand word sees a plain push. The
/// boundary is the one path a call may be pointed at and still count as the
/// workspace; a directory outside it, or any exec path, is not.
pub(crate) fn git_targets_outside_root(content: &str, root: Option<&Path>) -> bool {
    if git_env_points_outside(content) {
        return true;
    }
    canonical_scan(content)
        .commands()
        .iter()
        .any(|command| command.runs("git") && git_global_points_outside(command.args(), root))
}

/// Whether a git call carries an environment assignment that points git at
/// another repository or loads a program of its choosing. The command
/// normalizer keeps an assignment it cannot vouch for rather than stepping over
/// it, and those are exactly the names that redirect git: GIT_DIR and
/// GIT_WORK_TREE name the repository and its working tree, GIT_EXEC_PATH names
/// where git runs its helpers, and the GIT_CONFIG family and the loader
/// variables change how git resolves its own behavior. A git call carrying one
/// acts on something other than this workspace.
fn git_env_points_outside(content: &str) -> bool {
    split_compound(content).iter().any(|segment| {
        // Resolve the real program through any launcher (env, nohup, sudo), so a
        // launcher between an assignment and git does not hide the call.
        let runs_git = matches!(
            stage_program(segment),
            Stage::Program { command, .. } if command.runs("git")
        );
        // Scan every word, not only the words before git, so an assignment that
        // stands between a launcher and the program is still read. Each span is
        // decoded and split on whitespace first, so an env split-string value
        // that carries the assignment inside a quoted word is read word by word
        // the way env itself splits it.
        runs_git
            && shell_word_spans(segment).into_iter().any(|span| {
                decode_word(span)
                    .split_whitespace()
                    .any(smuggles_assignment)
            })
    })
}

/// Whether one word carries an unstrippable assignment, either as the whole
/// word or as the value glued to an env split-string option. Only the env
/// split-string form is peeled, so a long option that merely holds the text,
/// such as a search pattern, is not misread as a variable assignment.
fn smuggles_assignment(word: &str) -> bool {
    if is_unstrippable_assignment(word) {
        return true;
    }
    let value = word
        .strip_prefix("--split-string=")
        .or_else(|| word.strip_prefix("-S"))
        .filter(|rest| !rest.is_empty());
    value.is_some_and(is_unstrippable_assignment)
}

/// Whether a word is a NAME=value assignment the command normalizer keeps
/// rather than steps over. Those are exactly the assignments that rebind how
/// the program behind them starts, which is why the normalizer refuses to strip
/// them and the same predicate flags them here.
fn is_unstrippable_assignment(word: &str) -> bool {
    is_assignment_word(word) && !is_env_assignment(word)
}

/// Whether a word is syntactically a NAME=value assignment, whatever the name
/// means.
fn is_assignment_word(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether the global options of one git command direct it outside the root. A
/// directory option counts as inside only when it resolves to the root itself; a
/// relative spelling is joined to the root the way the shell tool starts there.
fn git_global_points_outside(args: &[String], root: Option<&Path>) -> bool {
    let mut index = 0;
    while index < args.len() {
        let word = args[index].as_str();
        if word == "--exec-path" || word.starts_with("--exec-path=") {
            // An exec path names the programs git runs, so it reaches a host or
            // a binary the user never configured, whatever directory it holds.
            return true;
        }
        let dir = if word == "-C" || word == "--git-dir" || word == "--work-tree" {
            index += 1;
            args.get(index).map(String::as_str)
        } else {
            // A glued form: --git-dir=<dir>, --work-tree=<dir>, or -C<dir>. A
            // bare -C is the separate-value form above.
            word.strip_prefix("--git-dir=")
                .or_else(|| word.strip_prefix("--work-tree="))
                .or_else(|| word.strip_prefix("-C"))
        };
        if let Some(dir) = dir
            && !dir_resolves_to_root(dir, root)
        {
            return true;
        }
        index += 1;
    }
    false
}

/// Whether a directory names the boundary root itself. Without a root there is
/// no trusted repository, so any other directory is outside.
fn dir_resolves_to_root(dir: &str, root: Option<&Path>) -> bool {
    let Some(root) = root else {
        return false;
    };
    let candidate = join_host_path(root, dir);
    match (normalize_tool_path(&candidate), normalize_tool_path(root)) {
        (Some(candidate), Some(root)) => candidate == root,
        _ => false,
    }
}

#[cfg(test)]
mod tests;
