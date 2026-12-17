//! Tree copy and restore passes for snapshots.

use std::fs::copy;
use std::fs::create_dir_all;
use std::fs::remove_file;
use std::fs::write;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;

use walkdir::DirEntry;
use walkdir::WalkDir;

use super::EXTRA_ROOTS_DIR;
use super::SnapshotStore;
use super::UndoEntry;
use super::lease::namespace_lock_path;
use super::staging::pause_at_build_barrier;

/// Directories excluded from a snapshot: the snapshot store itself (prevents
/// self-referential explosion) plus large generated trees.
const EXCLUDED_DIRS: &[&str] = &[".houyicoder", ".claude", "target", "node_modules", ".git"];

/// Which root a copy pass walks: the workspace or one additional root.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RootRole {
    Workspace,
    Extra,
}

/// Which root a restore pass writes: the workspace or one additional root.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreScope {
    Workspace,
    Extra,
}

impl SnapshotStore {
    /// Total size (bytes) of the prunable workspace tree, excluding the
    /// snapshot store, any directory carrying a store lock marker, and
    /// EXCLUDED_DIRS. Used by the ext4 fallback policy: when
    /// reflink is unavailable and the workspace exceeds the threshold, the
    /// caller degrades to Ask rather than paying a full copy.
    pub fn workspace_size(&self) -> u64 {
        let mut total: u64 = 0;
        for entry in WalkDir::new(&self.workspace_root)
            .min_depth(1)
            .into_iter()
            .filter_entry(|e| !should_exclude(e, &self.workspace_root, &self.store_root))
            .flatten()
        {
            if entry.file_type().is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        total
    }

    /// Snapshot the workspace tree and every additional root into snap_dir.
    pub(super) fn copy_roots(
        &self,
        snap_dir: &Path,
        additional: &[PathBuf],
    ) -> std::io::Result<()> {
        // The workspace root maps to snap_dir/<rel>. Each additional writable
        // root (user-added working dir, outside the workspace) maps to
        // snap_dir/<extra dir>/<i>/<rel> so restore can route it back to its
        // original root via the extra_roots vec stored on the entry.
        self.copy_tree(&self.workspace_root, snap_dir, RootRole::Workspace)?;
        for (i, root) in additional.iter().enumerate() {
            if is_snapshot_store(root) {
                tracing::debug!(
                    "snapshot walk skips additional root {}: it is a snapshot store",
                    root.display()
                );
                continue;
            }
            let extra_dir = snap_dir.join(EXTRA_ROOTS_DIR).join(i.to_string());
            create_dir_all(&extra_dir)?;
            self.copy_tree(root, &extra_dir, RootRole::Extra)?;
        }
        Ok(())
    }

    /// Walk a single root (the workspace or one additional dir) and CoW-copy
    /// its contents into dst preserving the root-relative layout. EXCLUDED_DIRS
    /// and any snapshot store are skipped so a snapshot does not clone
    /// generated trees or prior snapshots. The workspace pass stops once
    /// after its first copied file when a test build barrier is armed.
    fn copy_tree(&self, src_root: &Path, dst_root: &Path, role: RootRole) -> std::io::Result<()> {
        let mut announced = role == RootRole::Extra;
        for entry in WalkDir::new(src_root)
            .min_depth(1)
            .into_iter()
            .filter_entry(|e| !should_exclude(e, src_root, &self.store_root))
        {
            let entry = entry?;
            let rel = entry.path().strip_prefix(src_root).unwrap_or(entry.path());
            let dst_path = dst_root.join(rel);
            if entry.file_type().is_dir() {
                create_dir_all(&dst_path)?;
            } else if entry.file_type().is_file() {
                if let Some(parent) = dst_path.parent() {
                    create_dir_all(parent)?;
                }
                reflink_copy::reflink_or_copy(entry.path(), &dst_path)?;
                if !announced {
                    announced = true;
                    pause_at_build_barrier("first-file");
                }
            }
        }
        Ok(())
    }

    /// Restore the workspace from an undo entry. Full CoW restore with no
    /// conflict check.
    pub fn restore(&self, entry: &UndoEntry) -> std::io::Result<()> {
        let result = self.restore_inner(entry);
        if result.is_ok()
            && let Some(a) = &self.audit
        {
            a.undo_applied(entry);
        }
        result
    }

    fn restore_inner(&self, entry: &UndoEntry) -> std::io::Result<()> {
        match entry {
            UndoEntry::CoWSnapshot {
                store_path,
                extra_roots,
                ..
            } => {
                // Restore the workspace tree: entries directly under store_path
                // map back to workspace_root. The additional-roots subtree
                // maps to extra_roots[i] (the additional writable roots
                // snapshotted alongside). Skip that subtree in the workspace
                // pass.
                self.restore_tree(store_path, &self.workspace_root, RestoreScope::Workspace)?;
                for (i, root) in extra_roots.iter().enumerate() {
                    let extra_dir = store_path.join(EXTRA_ROOTS_DIR).join(i.to_string());
                    if extra_dir.exists() {
                        self.restore_tree(&extra_dir, root, RestoreScope::Extra)?;
                    }
                }
                Ok(())
            }
            UndoEntry::BeforeImage { path, before } => match before {
                Some(bytes) => write(path, bytes),
                None => remove_file(path).or_else(|e| {
                    if e.kind() == ErrorKind::NotFound {
                        Ok(())
                    } else {
                        Err(e)
                    }
                }),
            },
        }
    }

    /// Restore one root from its snapshot sub-tree.
    fn restore_tree(
        &self,
        src_root: &Path,
        dst_root: &Path,
        scope: RestoreScope,
    ) -> std::io::Result<()> {
        for entry in WalkDir::new(src_root).min_depth(1).into_iter() {
            let entry = entry?;
            let rel = entry.path().strip_prefix(src_root).unwrap_or(entry.path());
            // Skip the additional-roots subtree in the workspace-restore pass:
            // it belongs to additional roots and is restored separately.
            if scope == RestoreScope::Workspace
                && rel
                    .components()
                    .next()
                    .is_some_and(|c| c.as_os_str() == EXTRA_ROOTS_DIR)
            {
                continue;
            }
            let dst = dst_root.join(rel);
            if entry.file_type().is_dir() {
                create_dir_all(&dst)?;
            } else if entry.file_type().is_file() {
                if let Some(parent) = dst.parent() {
                    create_dir_all(parent)?;
                }
                copy(entry.path(), &dst)?;
            }
        }
        Ok(())
    }
}

/// True if the entry is an excluded directory: the store root, any directory
/// carrying the snapshot store lock marker, or one of the EXCLUDED_DIRS at the
/// walked root's top level. The lock marker probe runs only on directories.
fn should_exclude(entry: &DirEntry, root: &Path, store_root: &Path) -> bool {
    let path = entry.path();
    let is_store = entry.file_type().is_dir() && is_snapshot_store(path);
    if path.starts_with(store_root) || is_store {
        return true;
    }
    let rel = path.strip_prefix(root).unwrap_or(path);
    if let Some(first) = rel.iter().next() {
        let name = first.to_string_lossy();
        if EXCLUDED_DIRS.contains(&name.as_ref()) || name.starts_with("target-") {
            return true;
        }
    }
    false
}

/// True when a directory carries the namespace lock marker of a snapshot
/// store, so a walk never copies another store's snapshots into a snapshot.
fn is_snapshot_store(dir: &Path) -> bool {
    namespace_lock_path(dir).is_file()
}

#[cfg(test)]
pub(super) mod tests;
