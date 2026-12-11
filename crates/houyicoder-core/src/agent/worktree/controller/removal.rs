//! Removing a managed worktree by slug, for a tree no session is inside.

use std::path::Path;
use std::path::PathBuf;

use super::WorktreeController;
use crate::agent::worktree::leftover;
use crate::agent::worktree::session as worktree_session;
use crate::agent::worktree::session::WorktreeError;
use crate::agent::worktree::session::canonicalize;
use houyicoder_context::HookEventKind;
use tokio::task::spawn_blocking;

impl WorktreeController {
    /// Remove a managed worktree by slug without a session in it.
    ///
    /// The session's own exit path can only take apart the tree the session
    /// works in, so a tree left behind by an earlier process — a resumed
    /// session holds no record of entering it — had no host-side removal at
    /// all, and the only route left was a shell removal, which the fence
    /// refuses wherever the tree carries a protected path. This takes the same
    /// managed path the exit uses: the creation record, then Git's own removal
    /// and branch deletion, all outside the fence.
    ///
    /// The tree the session currently works in is refused: it is removed by
    /// exiting it, so the session state cannot be left describing a directory
    /// that no longer exists.
    /// The removal is conservative unless the caller accepted the loss. A
    /// forced removal deletes uncommitted work and an unmerged branch, and the
    /// only thing that can authorize that is a caller saying so; a slug alone
    /// says which tree, not what may be destroyed. Without that acceptance
    /// Git's own refusals stand: a dirty tree and an unmerged branch both stop
    /// the removal instead of being thrown away.
    pub async fn remove_managed(
        &self,
        slug: &str,
        discard_changes: bool,
    ) -> Result<PathBuf, WorktreeError> {
        worktree_session::validate_worktree_slug(slug)?;
        let path = worktree_session::worktree_path_for(&self.repo_root, slug);
        {
            let active = self.session.lock().expect("session lock");
            if let Some(active) = active.as_ref()
                && canonicalize(&active.session.worktree_path).is_ok_and(|at| at == path)
            {
                return Err(WorktreeError::ActiveTree { path });
            }
        }
        let repo_root = self.repo_root.clone();
        let slug_owned = slug.to_string();
        spawn_blocking(move || {
            if discard_changes {
                worktree_session::remove_worktree(&repo_root, &slug_owned)
            } else {
                worktree_session::remove_clean_worktree(&repo_root, &slug_owned)
            }
        })
        .await
        .map_err(|e| WorktreeError::Git {
            stderr: format!("the removal task ended: {e}"),
        })??;
        self.fire_worktree_event(HookEventKind::WorktreeRemove, path.clone())
            .await;
        Ok(path)
    }

    /// Remove the worktree a path names, whether Git still lists it as a
    /// worktree or only a de-registered shell is left in its slot.
    ///
    /// A path that resolves to a worktree takes the removal a tree this session
    /// is not inside allows: a tree this product created goes through its
    /// creation record, any other tree through Git's own listing and branch
    /// rules. A path that does not resolve is a shell Git no longer lists, and
    /// takes the sweep instead, which is the only route that can reach a
    /// directory a sandboxed delete left behind under a protected path.
    ///
    /// Conservative unless the caller accepted the loss. Without discard a
    /// worktree holding uncommitted work or unmerged commits refuses with the
    /// count, and a leftover holding anything past its control-plane settings
    /// refuses with the first entry that is not. The repository work runs off
    /// the async thread, as the slug removal does.
    pub async fn remove_at_path(
        &self,
        path: &Path,
        discard_changes: bool,
    ) -> Result<PathBuf, WorktreeError> {
        // Resolve on this thread first so a live tree is refused here, under
        // the same active-tree and main-checkout guards every removal takes,
        // rather than inside the blocking task where the refusal would read as
        // a Git failure.
        let resolved = match self.target_at(path) {
            Ok(target) => Some(target),
            Err(WorktreeError::Identity { .. }) => None,
            Err(other) => return Err(other),
        };
        let repo_root = self.repo_root.clone();
        let path = path.to_path_buf();
        let removed = spawn_blocking(move || match resolved {
            Some(target) => {
                let at = target.path().to_path_buf();
                if discard_changes {
                    worktree_session::remove_target(&repo_root, &target)?;
                } else {
                    worktree_session::remove_clean_target(&repo_root, &target)?;
                }
                Ok(at)
            }
            None => leftover::remove_leftover(&repo_root, &path, discard_changes),
        })
        .await
        .map_err(|e| WorktreeError::Git {
            stderr: format!("the removal task ended: {e}"),
        })??;
        self.fire_worktree_event(HookEventKind::WorktreeRemove, removed.clone())
            .await;
        Ok(removed)
    }
}
