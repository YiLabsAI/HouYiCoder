//! Keep the repository's own Git status free of the local state this product
//! writes beside it.
//!
//! A session stores worktrees, memory, snapshots, and local settings in the
//! workspace's local state directory. None of those belong in the user's
//! commits, and asking every user to edit .gitignore would either be missed
//! or would hide the settings, skills, and agents beside them that are meant
//! to be shared. Git's per-clone info/exclude is exactly the place for state
//! that is not shared, so the host extends it idempotently and never touches
//! .gitignore.

use crate::composition::worktree::git_common_dir_from_layout;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::ErrorKind;
use std::io::Write;
use std::path::Path;

/// Local state that must never appear in a user's Git status. The set covers
/// every directory and file the host and its tools write beside the workspace:
/// managed worktrees, worktree bookkeeping, memory, snapshots, local
/// settings, the lock files the atomic writers leave, and the diagnostic log.
const LOCAL_STATE_PATTERNS: &[&str] = &[
    ".houyicoder/worktrees/",
    ".houyicoder/worktree-state/",
    ".houyicoder/memory/",
    ".houyicoder/snapshots/",
    ".houyicoder/*.local.json",
    ".houyicoder/*.lock",
    ".houyicoder/.*.lock",
    ".houyicoder/debug.log",
];

/// Add the local-state patterns to the repository's info/exclude when a
/// workspace is a Git work tree. Every pattern already present is left
/// alone, so repeated calls and a hand-edited file both stay stable.
///
/// A workspace that is not a Git work tree is a no-op: there is no status to
/// keep clean. The caller decides how to report an IO failure, because a
/// repository that refuses the write (a read-only clone, for instance) must
/// not cost the session.
pub fn exclude_local_state(workspace: &Path) -> io::Result<()> {
    let Some(common) = git_common_dir_from_layout(workspace) else {
        return Ok(());
    };
    let path = common.join("info").join("exclude");
    let existing = match fs::read_to_string(&path) {
        Ok(body) => body,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let missing: Vec<&str> = LOCAL_STATE_PATTERNS
        .iter()
        .copied()
        .filter(|pattern| !existing.lines().any(|line| line.trim_end() == *pattern))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut body = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        body.push('\n');
    }
    for pattern in missing {
        body.push_str(pattern);
        body.push('\n');
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?
        .write_all(body.as_bytes())
}

#[cfg(test)]
mod tests;
