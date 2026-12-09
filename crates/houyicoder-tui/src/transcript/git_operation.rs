//! Git-operation surfacing for the collapsed tool-use summary: when a bash
//! command runs git commit, git push, gh pr create, etc, the summary
//! reads "committed abc123, pushed to main, created PR #42" instead of
//! counting the call as a generic bash command. A git-operation detector:
//! segment-level command parsing (splitting at shell separators with
//! quote awareness, identifying the git subcommand past global options)
//! plus parsing the SHA, branch, or PR URL out of stdout and stderr.

use std::sync::LazyLock;

use regex::Regex;
use std::collections::HashMap;

mod shell;
use shell::*;

static PR_COMMIT_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[\w./-]+(?: \(root-commit\))? ([0-9a-f]+)\]").unwrap());

static PR_PUSH_BRANCH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*[+\-*!= ]?\s*(?:\[new branch\]|\S+\.\.+\S+)\s+\S+\s*->\s*(\S+)").unwrap()
});

static PR_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://github\.com/([^/]+/[^/]+)/pull/(\d+)").unwrap());

static PR_URL_FIND_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://github\.com/[^/\s]+/[^/\s]+/pull/\d+").unwrap());

static PR_NUM_FROM_TEXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[Pp]ull request (?:\S+#)?#?(\d+)").unwrap());

/// The kind of commit a git commit produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum CommitKind {
    Committed,
    Amended,
    CherryPicked,
}

/// The branch action a git merge / git rebase produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BranchAction {
    Merged,
    Rebased,
}

/// The PR action a gh pr <verb> produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrAction {
    Created,
    Edited,
    Merged,
    Commented,
    Closed,
    Ready,
}

/// A parsed pull request number and action.
#[derive(Debug, Clone)]
pub(crate) struct PrInfo {
    pub number: u32,
    pub action: PrAction,
}

/// One git operation parsed from a bash command + its output. Stored per
/// fold group so the summary can surface "committed abc123, pushed to main".
#[derive(Debug, Clone)]
pub(crate) struct GitOperation {
    pub commit: Option<(String, CommitKind)>,
    pub push: Option<String>,
    pub branch: Option<(String, BranchAction)>,
    pub pr: Option<PrInfo>,
}

impl GitOperation {
    /// Whether every field is None. A git command that produced no SHA,
    /// branch, or PR (git push with Everything up-to-date, git merge with
    /// Already up to date) yields an empty GitOperation that must not render as a
    /// fold-group summary.
    pub(crate) fn is_empty(&self) -> bool {
        self.commit.is_none() && self.push.is_none() && self.branch.is_none() && self.pr.is_none()
    }
}

/// Whether a bash command is a git operation worth surfacing. Splits the
/// command into shell segments so a git verb appearing inside a grep
/// pattern, echo string, or comment does not match.
pub(crate) fn is_git_operation_command(command: &str) -> bool {
    for seg in split_command_segments(command) {
        let parsed = ParsedSegment::new(seg);
        if let Some(sub) = parsed.git_subcommand()
            && is_git_operation_subcommand(sub)
        {
            return true;
        }
        if parsed.gh_pr_action().is_some() {
            return true;
        }
    }
    false
}

/// The git subcommands whose output the fold summary surfaces.
fn is_git_operation_subcommand(sub: &str) -> bool {
    matches!(sub, "commit" | "cherry-pick" | "push" | "merge" | "rebase")
}

/// Parse the commit SHA from git commit output ([branch sha] message,
/// [branch (root-commit) sha] for the first commit). Returns the short
/// 6-char form the summary shows.
fn parse_commit_id(output: &str) -> Option<String> {
    PR_COMMIT_ID_RE
        .captures(output)
        .and_then(|c| c.get(1))
        .map(|m| {
            let sha = m.as_str();
            sha.get(..6).unwrap_or(sha).to_string()
        })
}

/// Parse the branch name from git push output (the ref-update line writes
/// to stderr; the caller passes stdout+stderr concatenated).
fn parse_push_branch(output: &str) -> Option<String> {
    PR_PUSH_BRANCH_RE
        .captures(output)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Find a GitHub PR URL embedded in stdout + parse the number.
fn find_pr_in_output(output: &str) -> Option<(u32, String)> {
    let m = PR_URL_FIND_RE.find(output)?;
    let caps = PR_URL_RE.captures(m.as_str())?;
    let num = caps.get(2)?.as_str().parse().ok()?;
    Some((num, m.as_str().to_string()))
}

/// Parse a PR number from gh pr merge/close/ready text output (no URL;
/// prints "pull request #N").
fn parse_pr_number_from_text(output: &str) -> Option<u32> {
    PR_NUM_FROM_TEXT_RE
        .captures(output)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse().ok())
}

/// Scan a bash command + output (stdout+stderr concatenated) for git
/// operations to surface. Splits the command into shell segments so a git
/// verb inside a grep pattern does not match; parses the SHA, branch, or
/// PR from the output of the matching segment.
pub(crate) fn detect_git_operation(command: &str, output: &str) -> GitOperation {
    let mut operation = GitOperation {
        commit: None,
        push: None,
        branch: None,
        pr: None,
    };
    for seg in split_command_segments(command) {
        let parsed = ParsedSegment::new(seg);
        if let Some(sub) = parsed.git_subcommand() {
            match sub {
                "commit" | "cherry-pick" => {
                    if let Some(sha) = parse_commit_id(output) {
                        let kind = if sub == "cherry-pick" {
                            CommitKind::CherryPicked
                        } else if parsed.git_args().iter().any(|a| a == "--amend") {
                            CommitKind::Amended
                        } else {
                            CommitKind::Committed
                        };
                        operation.commit = Some((sha, kind));
                    }
                }
                "push" => {
                    if let Some(branch) = parse_push_branch(output) {
                        operation.push = Some(branch);
                    }
                }
                "merge" => {
                    if (output.contains("Fast-forward") || output.contains("Merge made by"))
                        && let Some(ref_) = parse_ref_from_args(parsed.git_args())
                    {
                        operation.branch = Some((ref_, BranchAction::Merged));
                    }
                }
                "rebase" => {
                    if output.contains("Successfully rebased")
                        && let Some(ref_) = parse_ref_from_args(parsed.git_args())
                    {
                        operation.branch = Some((ref_, BranchAction::Rebased));
                    }
                }
                _ => {}
            }
        }
        if let Some(action) = parsed.gh_pr_action() {
            if let Some((num, _)) = find_pr_in_output(output) {
                operation.pr = Some(PrInfo {
                    number: num,
                    action,
                });
            } else if let Some(num) = parse_pr_number_from_text(output) {
                operation.pr = Some(PrInfo {
                    number: num,
                    action,
                });
            }
        }
    }
    operation
}

/// Extract the target ref from a git merge or rebase segment's arguments:
/// the first non-flag argument that is not a shell separator or a
/// redirection operator.
fn parse_ref_from_args(args: &[String]) -> Option<String> {
    for a in args {
        if a.starts_with('&')
            || a.starts_with('|')
            || a.starts_with(';')
            || a.starts_with('>')
            || a.starts_with('<')
            || a.starts_with('#')
            || a.contains('>')
            || a.contains('<')
        {
            break;
        }
        if a.starts_with('-') {
            continue;
        }
        return Some(a.clone());
    }
    None
}

/// Build the (verb, value) pairs the summary renders for a group's git ops,
/// in a fixed order: commits (grouped by kind, SHAs joined), pushes
/// (branches deduped), branch merges/rebases, PRs. Each pair renders as
/// verb-dim + value-bold (the SHA/branch/ref/PR#N is the load-bearing part).
/// Commits group by kind so "committed abc, def" reads as one part, not two.
pub(crate) fn git_operation_parts(operations: &[GitOperation]) -> Vec<(String, String)> {
    let mut parts: Vec<(String, String)> = Vec::new();
    let mut by_kind: HashMap<CommitKind, Vec<String>> = HashMap::new();
    for operation in operations {
        if let Some((sha, kind)) = &operation.commit {
            by_kind.entry(*kind).or_default().push(sha.clone());
        }
    }
    for kind in [
        CommitKind::Committed,
        CommitKind::Amended,
        CommitKind::CherryPicked,
    ] {
        if let Some(shas) = by_kind.get(&kind) {
            if shas.is_empty() {
                continue;
            }
            let verb = match kind {
                CommitKind::Committed => "committed",
                CommitKind::Amended => "amended commit",
                CommitKind::CherryPicked => "cherry-picked",
            };
            parts.push((verb.to_string(), shas.join(", ")));
        }
    }
    let mut pushes: Vec<String> = operations.iter().filter_map(|o| o.push.clone()).collect();
    pushes.sort();
    pushes.dedup();
    if !pushes.is_empty() {
        parts.push(("pushed to".into(), pushes.join(", ")));
    }
    for operation in operations {
        if let Some((ref_, action)) = &operation.branch {
            let verb = match action {
                BranchAction::Merged => "merged",
                BranchAction::Rebased => "rebased onto",
            };
            parts.push((verb.to_string(), ref_.clone()));
        }
    }
    for operation in operations {
        if let Some(pr) = &operation.pr {
            let verb = match pr.action {
                PrAction::Created => "created",
                PrAction::Edited => "edited",
                PrAction::Merged => "merged",
                PrAction::Commented => "commented on",
                PrAction::Closed => "closed",
                PrAction::Ready => "marked ready",
            };
            parts.push((verb.to_string(), format!("PR #{}", pr.number)));
        }
    }
    parts
}

#[cfg(test)]
mod tests;
