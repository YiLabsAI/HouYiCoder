//! Sweeping a de-registered worktree directory out of a managed slot.
//!
//! A leftover directory is a worktree directory Git no longer lists but that
//! survives on disk: a removal that detached the registration and could not
//! finish, or a sandboxed delete the fence stopped at a protected settings
//! file. The host sweeps it outside the fence, under the checks below.

use std::ffi::OsStr;
use std::fs::read_dir;
use std::path::Path;
use std::path::PathBuf;

use super::cleanup::remove_tree;
use super::identify::TargetFingerprint;
use super::identify::listed_in_git;
use super::session::WorktreeError;
use super::session::canonicalize;

/// The worktree slots under a repository, relative to its root. A directory in
/// one of these holds a worktree this product created, or one another tool did.
const SLOTS: [(&str, &str); 2] = [(".houyicoder", "worktrees"), (".claude", "worktrees")];

/// The control-plane containers a de-registered leftover may still hold.
/// Entries past an empty directory count as control files only inside one of
/// these, where the settings files the fence protects are what a sandbox delete
/// leaves behind.
const CONTROL_DIRS: [&str; 2] = [".claude", ".houyicoder"];

/// Remove a de-registered worktree directory under a managed slot.
///
/// The act is conservative unless the caller accepted the loss. A directory
/// holding only empty directories and control-plane settings files is swept as
/// it stands; one holding anything else refuses and names the first unexpected
/// entry, so the caller can decide with the loss in view. With discard, the
/// whole directory goes regardless of what it holds.
///
/// Every refusal happens before the walk deletes: the path has to resolve to a
/// direct child of a slot that itself resolves inside the repository, Git must
/// not still list it as a worktree (a session inside a listed tree removes it),
/// and the directory carries its identity so the delete acts on the directory checked.
pub fn remove_leftover(
    repo_root: &Path,
    path: &Path,
    discard_changes: bool,
) -> Result<PathBuf, WorktreeError> {
    let repo_root = canonicalize(repo_root)?;
    let resolved = canonicalize(path)?;
    let slot = resolve_slot(&repo_root, &resolved)?;
    if listed_in_git(&repo_root, &resolved)? {
        return Err(WorktreeError::NotLeftover {
            path: resolved,
            reason:
                "Git still lists it as a worktree of the repository, so a session inside it removes it"
                    .to_string(),
        });
    }
    if !discard_changes && let Some(entry) = first_unexpected_entry(&resolved)? {
        let shown = relative_to_slot(&resolved, &slot, &entry);
        return Err(WorktreeError::LeftoverNotEmpty {
            path: resolved,
            reason: format!(
                "{} is not a control-plane setting or an empty directory",
                shown.display()
            ),
        });
    }
    let fingerprint = TargetFingerprint::read(&resolved)?;
    remove_tree(&resolved, fingerprint).map_err(|reason| WorktreeError::State {
        path: resolved.clone(),
        reason,
    })?;
    Ok(resolved)
}

/// The slot a resolved directory sits directly under, or a refusal naming the
/// slots a caller may sweep. The slot is anchored to the repository first: a
/// slot replaced by a link would otherwise let a sweep delete outside the
/// repository while every check agreed the directory sat under its own slot.
fn resolve_slot(repo_root: &Path, resolved: &Path) -> Result<PathBuf, WorktreeError> {
    let parent = resolved.parent();
    for (outer, inner) in SLOTS {
        if let Ok(slot) = canonicalize(&repo_root.join(outer).join(inner))
            && slot.starts_with(repo_root)
            && parent == Some(slot.as_path())
        {
            return Ok(slot);
        }
    }
    Err(WorktreeError::NotLeftover {
        path: resolved.to_path_buf(),
        reason: format!(
            "it is not a direct child of a worktree slot this tool sweeps ({})",
            SLOTS
                .iter()
                .map(|(outer, inner)| format!("{outer}/{inner}"))
                .collect::<Vec<_>>()
                .join(" or ")
        ),
    })
}

/// The first entry under a leftover directory that is neither an empty
/// directory nor a control-plane settings file, or None when the directory holds
/// only control files. A link is always such an entry: the sweep removes a link
/// by its own name, but a link is the one entry a directory that looks empty
/// would not hold, so it refuses rather than silently deleting something
/// unexpected.
fn first_unexpected_entry(root: &Path) -> Result<Option<PathBuf>, WorktreeError> {
    walk_leftover_dir(root, false)
}

/// Walk a directory, descending into empty subdirectories and into the
/// control-plane containers. The control flag is set once the walk enters a
/// container, where settings files are the accepted entries; everywhere else
/// only an empty directory is.
fn walk_leftover_dir(dir: &Path, control: bool) -> Result<Option<PathBuf>, WorktreeError> {
    let entries = read_dir(dir).map_err(|error| WorktreeError::State {
        path: dir.to_path_buf(),
        reason: format!("it could not be listed: {error}"),
    })?;
    for entry in entries {
        let entry = entry.map_err(|error| WorktreeError::State {
            path: dir.to_path_buf(),
            reason: format!("it could not be listed: {error}"),
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| WorktreeError::State {
            path: path.clone(),
            reason: format!("it could not be read: {error}"),
        })?;
        if file_type.is_symlink() {
            return Ok(Some(path));
        }
        if file_type.is_dir() {
            let child_control =
                control || CONTROL_DIRS.iter().any(|known| entry.file_name() == *known);
            if let Some(found) = walk_leftover_dir(&path, child_control)? {
                return Ok(Some(found));
            }
        } else if file_type.is_file() {
            if control && is_settings_file(&entry.file_name()) {
                continue;
            }
            return Ok(Some(path));
        } else {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// Whether a name is a control-plane settings file. Both tools write
/// settings.json and a local override beside it, and either is what a sandbox
/// delete leaves behind.
fn is_settings_file(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with("settings") && name.ends_with(".json")
}

/// A path shown relative to the leftover's slot, so a refusal names what the
/// caller can act on rather than an absolute path they did not choose.
fn relative_to_slot(leftover: &Path, slot: &Path, entry: &Path) -> PathBuf {
    match entry.strip_prefix(slot) {
        Ok(relative) => leftover
            .file_name()
            .map(|name| PathBuf::from(name).join(relative))
            .unwrap_or_else(|| PathBuf::from(relative)),
        Err(_) => entry.to_path_buf(),
    }
}

#[cfg(test)]
mod tests;
