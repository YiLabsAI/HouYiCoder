//! Memory lifecycle operations for the markdown memory provider: promoting,
//! demoting, replacing, archiving, restoring, deleting, and reconciling topic
//! records across scopes, keeping derived indexes consistent under cross-process
//! root locks.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::Path;
use std::time::SystemTime;

use houyicoder_api::agent_event::{MemoryChange, MemoryOperation};
use houyicoder_api::memory::MemoryWriteOutcome;
use houyicoder_context::{
    MemoryEntry, MemoryError, MemoryOrigin, MemoryScope, MemorySummary, MemoryType,
};

use super::MarkdownMemoryProvider;
use super::io::{
    StatRecord, list_memories_impl, relocate_record, sanitize_key, stored_origin_at,
    validate_index_key,
};
use super::stats::{SESSION_DEDUP_WINDOW, push_session};

const ARCHIVE_DIR: &str = "archive";

/// The counts taken from the records a merge archived, plus the session
/// lists they carried, accumulated across the archived keys.
#[derive(Default)]
struct ArchivedBatch {
    hits: u64,
    violations: u64,
    occurrences: u64,
    sessions: Vec<String>,
    archived_any: bool,
}

fn move_topic(src: &Path, dst: &Path) -> Result<(), MemoryError> {
    if fs::rename(src, dst).is_err() {
        relocate_record(src, dst)?;
    }
    Ok(())
}

/// Refuse background deletion or archival of a topic authored by the user or
/// the primary agent, including hand-written files without frontmatter.
fn guard_background_target(
    requester: MemoryOrigin,
    topic_path: &Path,
    action: &str,
) -> Result<(), MemoryError> {
    if requester.is_background()
        && matches!(
            stored_origin_at(topic_path)?,
            Some(MemoryOrigin::User | MemoryOrigin::PrimaryAgent)
        )
    {
        return Err(MemoryError::InvalidPath(format!(
            "background writer cannot {action} user or primary agent memory"
        )));
    }
    Ok(())
}

/// Stamp a file as freshly modified. Promotion is an edit of the record's
/// standing, so the file it lands in carries the newest time; a failure is
/// only a lost tie-break, never a lost write.
fn touch_file(path: &Path) {
    let file = match OpenOptions::new().append(true).open(path) {
        Ok(file) => file,
        Err(e) => {
            tracing::debug!("memory promote: {} not stamped: {e}", path.display());
            return;
        }
    };
    if let Err(e) = file.set_modified(SystemTime::now()) {
        tracing::debug!("memory promote: {} not stamped: {e}", path.display());
    }
}

impl MarkdownMemoryProvider {
    /// Promote a topic into the project scope, then rebuild both derived
    /// indexes. Repeated promotion is idempotent.
    pub(super) fn promote_impl(&self, key: &str) -> Result<(), MemoryError> {
        let key = sanitize_key(key)?;
        // Keep topic and index changes in one critical section, across
        // processes as well as within this one.
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        let _root_locks = self.lock_roots()?;
        let auto_root = self.write_root().to_path_buf();
        let project_root = self.root_for_scope(MemoryScope::Project).to_path_buf();
        let src_topic = auto_root.join(format!("{key}.md"));
        let dst_topic = project_root.join(format!("{key}.md"));
        let exists_in_auto = src_topic.is_file();
        let exists_in_project = dst_topic.is_file();
        if !exists_in_auto && !exists_in_project {
            return Err(MemoryError::NotFound);
        }
        // Reconcile the topic files across the two roots. When both roots
        // hold a copy, the project copy is the explicit source of truth, so
        // the auto copy goes. When only the auto copy exists, it moves into
        // the project root. When only the project copy exists, the move
        // changes nothing, which makes a repeated promote idempotent.
        fs::create_dir_all(&project_root).map_err(|_| MemoryError::Io)?;
        // Both indexes describe this key and both change now. Mark them before
        // the topic moves, so a publish that fails leaves the next session a
        // reason to repair both roots instead of one stale row each way.
        Self::mark_index_dirty(&auto_root)?;
        Self::mark_index_dirty(&project_root)?;
        if exists_in_auto && exists_in_project {
            if fs::remove_file(&src_topic).is_err() {
                tracing::warn!("memory promote: auto copy of {key} left in place");
            }
        } else if exists_in_auto && fs::rename(&src_topic, &dst_topic).is_err() {
            // A rename within one filesystem is atomic. Across devices it
            // fails, and the fallback writes the destination atomically
            // before removing the source.
            relocate_record(&src_topic, &dst_topic)?;
        }
        // Regenerate both indexes under the same lock, so the auto root loses
        // the pointer and the project root gains it. The project copy does
        // not need a fresh modification time to win the dedup: a same-key
        // collision resolves by scope rank, and the project scope outranks
        // the auto scope.
        drop(self.rebuild_index_impl_locked());
        Ok(())
    }

    /// Demote a topic into the auto scope and rebuild both derived indexes.
    /// Repeated demotion is idempotent.
    pub(super) fn demote_impl(&self, key: &str) -> Result<(), MemoryError> {
        let key = sanitize_key(key)?;
        // Keep topic and index changes in one critical section, across
        // processes as well as within this one.
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        let _root_locks = self.lock_roots()?;
        let auto_root = self.write_root().to_path_buf();
        let project_root = self.root_for_scope(MemoryScope::Project).to_path_buf();
        let src_topic = project_root.join(format!("{key}.md"));
        let dst_topic = auto_root.join(format!("{key}.md"));
        let exists_in_project = src_topic.is_file();
        let exists_in_auto = dst_topic.is_file();
        if !exists_in_project && !exists_in_auto {
            return Err(MemoryError::NotFound);
        }
        // Reconcile the topic files. When both roots hold a copy, the auto
        // copy is the recall-on-demand target, so the project copy goes and
        // the project root no longer carries the topic. When only the
        // project copy exists, it moves into the auto root. When only the
        // auto copy exists, the move changes nothing, which makes a repeated
        // demote idempotent.
        fs::create_dir_all(&auto_root).map_err(|_| MemoryError::Io)?;
        // The project index loses this row and the automatic index gains it.
        // Both markers go down before the move, so a failed publish is
        // repaired on the next start.
        Self::mark_index_dirty(&auto_root)?;
        Self::mark_index_dirty(&project_root)?;
        if exists_in_project && exists_in_auto {
            if fs::remove_file(&src_topic).is_err() {
                tracing::warn!("memory demote: project copy of {key} left in place");
            }
        } else if exists_in_project && fs::rename(&src_topic, &dst_topic).is_err() {
            // A rename within one filesystem is atomic. Across devices it
            // fails, and the fallback writes the destination atomically
            // before removing the source.
            relocate_record(&src_topic, &dst_topic)?;
        }
        // Step two: regenerate both indexes under the same lock.
        drop(self.rebuild_index_impl_locked());
        Ok(())
    }

    /// Delete one topic under the provider and root locks. The origin check
    /// runs after the locks are held, so another process cannot swap a
    /// protected topic in between the check and the removal.
    pub(super) fn delete_memory_in_scope_impl(
        &self,
        key: &str,
        scope: MemoryScope,
        requester: MemoryOrigin,
    ) -> Result<(), MemoryError> {
        let key = sanitize_key(key)?;
        let topic_root = self.root_for_scope(scope).to_path_buf();
        let topic_path = topic_root.join(format!("{key}.md"));
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        let _root_locks = self.lock_roots()?;
        guard_background_target(requester, &topic_path, "delete")?;
        let index_was_dirty = Self::index_marked_dirty(&topic_root);
        Self::mark_index_dirty(&topic_root)?;
        let removed = fs::remove_file(&topic_path);
        if removed.is_err() && !index_was_dirty {
            Self::clear_index_dirty(&topic_root);
        }
        match removed {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(MemoryError::NotFound);
            }
            Err(_) => return Err(MemoryError::Io),
        }
        let mut stats = self.load_stats();
        if stats.remove(key.as_str()).is_some() {
            self.save_stats(&stats);
        }
        if let Err(e) = self.rebuild_index_impl_locked() {
            tracing::warn!("memory delete: index rebuild failed (heals next session): {e}");
        }
        Ok(())
    }

    /// Move one topic into the scope's archive directory under the provider
    /// and root locks. The origin check runs after the locks are held, so
    /// another process cannot swap a protected topic in between the check and
    /// the move.
    pub(super) fn archive_impl(
        &self,
        key: &str,
        scope: MemoryScope,
        requester: MemoryOrigin,
    ) -> Result<(), MemoryError> {
        let key = sanitize_key(key)?;
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        let _root_locks = self.lock_roots()?;
        let topic_root = self.root_for_scope(scope).to_path_buf();
        let topic_path = topic_root.join(format!("{key}.md"));
        if !topic_path.is_file() {
            return Err(MemoryError::NotFound);
        }
        guard_background_target(requester, &topic_path, "archive")?;
        let archive_dir = topic_root.join(ARCHIVE_DIR);
        fs::create_dir_all(&archive_dir).map_err(|_| MemoryError::Io)?;
        Self::mark_index_dirty(&topic_root)?;
        move_topic(&topic_path, &archive_dir.join(format!("{key}.md")))?;
        // Keep the stats row intact so restoring this archived entry recovers
        // its accumulated recall hits, violations, and occurrence count.
        drop(self.rebuild_index_impl_locked());
        Ok(())
    }

    pub(super) fn restore_impl(&self, key: &str, scope: MemoryScope) -> Result<(), MemoryError> {
        let key = sanitize_key(key)?;
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        let _root_locks = self.lock_roots()?;
        let topic_root = self.root_for_scope(scope).to_path_buf();
        let archive_path = topic_root.join(ARCHIVE_DIR).join(format!("{key}.md"));
        if !archive_path.is_file() {
            return Err(MemoryError::NotFound);
        }
        fs::create_dir_all(&topic_root).map_err(|_| MemoryError::Io)?;
        let dst_path = topic_root.join(format!("{key}.md"));
        Self::mark_index_dirty(&topic_root)?;
        move_topic(&archive_path, &dst_path)?;
        touch_file(&dst_path);
        drop(self.rebuild_index_impl_locked());
        Ok(())
    }

    pub(super) fn delete_archived_impl(
        &self,
        key: &str,
        scope: MemoryScope,
    ) -> Result<(), MemoryError> {
        let key = sanitize_key(key)?;
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        let _root_locks = self.lock_roots()?;
        let archive_path = self
            .root_for_scope(scope)
            .join(ARCHIVE_DIR)
            .join(format!("{key}.md"));
        match fs::remove_file(&archive_path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(MemoryError::NotFound);
            }
            Err(_) => return Err(MemoryError::Io),
        }
        if !self.key_exists_anywhere(&key) {
            let mut stats = self.load_stats();
            if stats.remove(&key).is_some() {
                self.save_stats(&stats);
            }
        }
        Ok(())
    }

    pub(super) fn list_archived_impl(&self) -> Vec<MemorySummary> {
        let mut out: Vec<MemorySummary> = Vec::new();
        let mut seen: HashSet<(String, usize)> = HashSet::new();
        for (root_index, root) in self.roots.iter().enumerate() {
            let archive_dir = root.join(ARCHIVE_DIR);
            for topic in Self::scan_root(&archive_dir) {
                if !seen.insert((topic.key.clone(), root_index)) {
                    continue;
                }
                let scope = if self.roots.len() == 1 {
                    MemoryScope::Auto
                } else {
                    MemoryScope::for_root_index(root_index)
                };
                if let Ok(fm) = self.read_frontmatter(&topic.path) {
                    out.push(
                        MemorySummary::new(
                            topic.key,
                            fm.description,
                            fm.memory_type,
                            scope,
                            topic.mtime,
                        )
                        .with_origin(fm.origin),
                    );
                }
            }
        }
        out.sort_by(|a, b| {
            b.mtime_secs
                .cmp(&a.mtime_secs)
                .then_with(|| a.key.cmp(&b.key))
        });
        out
    }

    pub(super) fn show_archived_impl(&self, key: &str, scope: MemoryScope) -> Option<MemoryEntry> {
        let key = sanitize_key(key).ok()?;
        let path = self
            .root_for_scope(scope)
            .join(ARCHIVE_DIR)
            .join(format!("{key}.md"));
        self.read_topic(&path, scope).ok()
    }

    pub(super) fn replace_in_scope_impl(
        &self,
        mut entry: MemoryEntry,
        scope: MemoryScope,
        replaces: &[String],
        session_id: Option<&str>,
    ) -> Result<MemoryWriteOutcome, MemoryError> {
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        entry.key = sanitize_key(&entry.key)?;
        validate_index_key(&entry.key)?;
        if entry.origin.is_background() && scope == MemoryScope::User && self.roots.len() > 1 {
            return Err(MemoryError::InvalidPath(
                "background writer cannot target user scope".into(),
            ));
        }
        let target_root = self.root_for_scope(scope).to_path_buf();
        let outcome = self.write_in_root(&target_root, &entry)?;
        if replaces.is_empty() {
            self.record_occurrence(&entry.key, outcome, entry.origin, session_id);
            return Ok(outcome);
        }
        let _root_locks = self.lock_roots()?;
        let mut stats = self.load_stats();
        let prior_sessions = stats
            .get(&entry.key)
            .map_or(Vec::new(), |s| s.occurrence_sessions.clone());
        let batch = self.archive_superseded(&entry, scope, replaces, &mut stats);
        if batch.archived_any {
            self.absorb_archived_stats(&entry, &mut stats, batch, prior_sessions, session_id);
            drop(self.rebuild_index_impl_locked());
        } else {
            self.record_occurrence(&entry.key, outcome, entry.origin, session_id);
        }
        Ok(outcome)
    }

    /// Archive every superseded key the replacement list names, moving its
    /// record into the archive directory and taking its stats out of the
    /// map for the caller to absorb.
    fn archive_superseded(
        &self,
        entry: &MemoryEntry,
        scope: MemoryScope,
        replaces: &[String],
        stats: &mut HashMap<String, StatRecord>,
    ) -> ArchivedBatch {
        let allowed_scopes: &[MemoryScope] = if entry.origin.is_background() {
            if scope == MemoryScope::Project {
                &[MemoryScope::Project, MemoryScope::Auto]
            } else {
                &[MemoryScope::Auto]
            }
        } else {
            match scope {
                MemoryScope::User => &[MemoryScope::User, MemoryScope::Auto],
                MemoryScope::Project => &[MemoryScope::Project, MemoryScope::Auto],
                MemoryScope::Auto => &[MemoryScope::Auto],
            }
        };
        let mut batch = ArchivedBatch::default();
        let mut seen = HashSet::new();
        for old in replaces {
            let Ok(clean) = sanitize_key(old) else {
                continue;
            };
            // Never archive the key just written when a model lists the target
            // key inside its own replacement list.
            if clean == entry.key || !seen.insert(clean.clone()) {
                continue;
            }
            let mut moved_this_key = false;
            for &cand_scope in allowed_scopes {
                if entry.origin.is_background()
                    && cand_scope == MemoryScope::User
                    && self.roots.len() > 1
                {
                    continue;
                }
                let cand_root = self.root_for_scope(cand_scope).to_path_buf();
                let cand_path = cand_root.join(format!("{clean}.md"));
                if !cand_path.is_file() {
                    continue;
                }
                if entry.origin.is_background()
                    && !matches!(
                        stored_origin_at(&cand_path),
                        Ok(Some(MemoryOrigin::Extractor | MemoryOrigin::Dream))
                    )
                {
                    continue;
                }
                let archive_dir = cand_root.join(ARCHIVE_DIR);
                if fs::create_dir_all(&archive_dir).is_ok() {
                    drop(Self::mark_index_dirty(&cand_root));
                    if move_topic(&cand_path, &archive_dir.join(format!("{clean}.md"))).is_ok() {
                        moved_this_key = true;
                        batch.archived_any = true;
                    }
                }
            }
            if moved_this_key {
                if let Some(st) = stats.remove(&clean) {
                    batch.hits = batch.hits.saturating_add(st.recall_hits);
                    batch.violations = batch.violations.saturating_add(st.gate_violations);
                    batch.occurrences = batch.occurrences.saturating_add(st.occurrences.max(1));
                    batch.sessions.extend(st.occurrence_sessions);
                } else {
                    batch.occurrences = batch.occurrences.saturating_add(1);
                }
            }
        }
        batch
    }

    /// Fold the archived counts into the merged target's stats, keeping the
    /// prior session list and the dedup window intact.
    fn absorb_archived_stats(
        &self,
        entry: &MemoryEntry,
        stats: &mut HashMap<String, StatRecord>,
        batch: ArchivedBatch,
        prior_sessions: Vec<String>,
        session_id: Option<&str>,
    ) {
        let prior_occurrences = stats.get(&entry.key).map_or(0, |s| s.occurrences);
        let target_stat = stats.entry(entry.key.clone()).or_default();
        target_stat.occurrences = prior_occurrences.saturating_add(batch.occurrences).max(1);
        target_stat.recall_hits = target_stat.recall_hits.saturating_add(batch.hits);
        target_stat.gate_violations = target_stat.gate_violations.saturating_add(batch.violations);
        let mut merged = prior_sessions;
        merged.extend(batch.sessions);
        // Dedup keeping the last occurrence of each session, then drop the
        // oldest from the head so the window holds the most recent sessions.
        let mut seen = HashSet::new();
        let mut deduped: Vec<String> = Vec::with_capacity(merged.len());
        for s in merged.iter().rev() {
            if seen.insert(s.clone()) {
                deduped.push(s.clone());
            }
        }
        deduped.reverse();
        if deduped.len() > SESSION_DEDUP_WINDOW {
            deduped.drain(..deduped.len() - SESSION_DEDUP_WINDOW);
        }
        merged = deduped;
        // A merged write by the dream never adds a session count: the
        // archived keys already carried their counts. An extractor or
        // primary agent merge counts once for a session the merged list
        // does not already hold.
        if let Some(session) = session_id
            && matches!(
                entry.origin,
                MemoryOrigin::Extractor | MemoryOrigin::PrimaryAgent
            )
            && push_session(&mut merged, session)
        {
            target_stat.occurrences = target_stat.occurrences.saturating_add(1);
        }
        target_stat.occurrence_sessions = merged;
        self.save_stats(stats);
    }

    /// Single-pass deterministic scope promotion, demotion, decay archival, and
    /// orphan-stat cleanup. Rebuilds affected indexes at most once.
    pub(super) fn reconcile_scopes_impl(&self, now_secs: u64) -> Vec<MemoryChange> {
        let _guard = self.write_lock.lock().expect("write lock poisoned");
        let Ok(_root_locks) = self.lock_roots() else {
            return Vec::new();
        };
        let summaries = list_memories_impl(self);
        let mut stats = self.load_stats();
        let multi_scope = self.roots.len() > 1;
        let auto_root = self.write_root().to_path_buf();
        let project_root = self.root_for_scope(MemoryScope::Project).to_path_buf();
        let mut changes = Vec::new();

        let auto_expire = self.auto_expire;
        for s in &summaries {
            if let Some(change) = Self::reconcile_entry(
                s,
                stats.get(&s.key),
                now_secs,
                multi_scope,
                auto_expire,
                &auto_root,
                &project_root,
            ) {
                changes.push(change);
            }
        }

        // Prune orphan stats keys that exist neither in active roots nor in archive.
        let before_stats = stats.len();
        stats.retain(|key, _| self.key_exists_anywhere(key));
        if stats.len() != before_stats {
            self.save_stats(&stats);
        }
        if !changes.is_empty() {
            drop(self.rebuild_index_impl_locked());
        }
        changes
    }

    fn reconcile_entry(
        s: &MemorySummary,
        stat: Option<&StatRecord>,
        now_secs: u64,
        multi_scope: bool,
        auto_expire: bool,
        auto_root: &Path,
        project_root: &Path,
    ) -> Option<MemoryChange> {
        let effective_scope = if multi_scope {
            s.scope
        } else {
            MemoryScope::Auto
        };
        let violations = stat.map(|r| r.gate_violations).unwrap_or(0);
        let occurrences = stat.map(|r| r.occurrences).unwrap_or(1);
        let hits = stat.map(|r| r.recall_hits).unwrap_or(0);
        let last_access = stat.map(|r| r.last_access_ts).unwrap_or(0);
        let unmodified_days = now_secs.saturating_sub(s.mtime_secs) / 86_400;
        let unrecalled_days = if last_access == 0 {
            unmodified_days
        } else {
            now_secs.saturating_sub(last_access) / 86_400
        };

        // Promotion:
        // Auto-scoped feedback rules with repeated violations/hits/occurrences promote to project scope.
        // Auto-scoped project facts with repeated recall hits (>= 8) or occurrences (>= 2) also promote
        // to project scope, ensuring high-frequency durable project facts survive and prioritize in the memory index
        // without crowding out active rules (which exclusively admits feedback rules).
        let eligible_for_promotion = match s.memory_type {
            MemoryType::Feedback => violations >= 2 || occurrences >= 2 || hits >= 8,
            MemoryType::Project => hits >= 8 || occurrences >= 2,
            _ => false,
        };

        if multi_scope && effective_scope == MemoryScope::Auto && eligible_for_promotion {
            let src = auto_root.join(format!("{}.md", s.key));
            let dst = project_root.join(format!("{}.md", s.key));
            if src.is_file() && fs::create_dir_all(project_root).is_ok() {
                drop(Self::mark_index_dirty(auto_root));
                drop(Self::mark_index_dirty(project_root));
                let moved = if dst.is_file() {
                    fs::remove_file(&src).is_ok()
                } else {
                    move_topic(&src, &dst).is_ok()
                };
                if moved {
                    // The moved file keeps its own modification time. The
                    // promotion decision comes from the counts, and a same-key
                    // collision later resolves by scope rank, so a stamped
                    // time would only fake evidence of a fresh write.
                    return Some(MemoryChange {
                        key: s.key.clone(),
                        operation: MemoryOperation::Promoted,
                        scope: MemoryScope::Project,
                    });
                }
            }
        }

        if multi_scope
            && effective_scope == MemoryScope::Project
            && !matches!(s.origin, MemoryOrigin::User | MemoryOrigin::PrimaryAgent)
            && unmodified_days >= 60
            && unrecalled_days >= 60
            && violations == 0
            && occurrences <= 1
            && hits == 0
        {
            let src = project_root.join(format!("{}.md", s.key));
            let dst = auto_root.join(format!("{}.md", s.key));
            if src.is_file() && fs::create_dir_all(auto_root).is_ok() {
                drop(Self::mark_index_dirty(auto_root));
                drop(Self::mark_index_dirty(project_root));
                let moved = if dst.is_file() {
                    fs::remove_file(&src).is_ok()
                } else {
                    move_topic(&src, &dst).is_ok()
                };
                if moved {
                    return Some(MemoryChange {
                        key: s.key.clone(),
                        operation: MemoryOperation::Demoted,
                        scope: MemoryScope::Auto,
                    });
                }
            }
        }

        // Time-based decay expiration:
        // Gated on auto_expire (default false) to prevent silent data loss based on unproven day thresholds.
        // Replaces in write_or_replace_in_scope always deterministically archives superseded copies.
        if auto_expire
            && effective_scope == MemoryScope::Auto
            && !matches!(s.origin, MemoryOrigin::User | MemoryOrigin::PrimaryAgent)
        {
            let expired = match s.memory_type {
                MemoryType::Project => unmodified_days >= 21 && unrecalled_days >= 30,
                MemoryType::Feedback => {
                    unmodified_days >= 60 && unrecalled_days >= 60 && violations == 0
                }
                MemoryType::Reference => unmodified_days >= 90 && unrecalled_days >= 90,
                MemoryType::User => false,
            };
            if expired {
                let src = auto_root.join(format!("{}.md", s.key));
                let archive_dir = auto_root.join(ARCHIVE_DIR);
                if src.is_file() && fs::create_dir_all(&archive_dir).is_ok() {
                    drop(Self::mark_index_dirty(auto_root));
                    if move_topic(&src, &archive_dir.join(format!("{}.md", s.key))).is_ok() {
                        return Some(MemoryChange {
                            key: s.key.clone(),
                            operation: MemoryOperation::Archived,
                            scope: MemoryScope::Auto,
                        });
                    }
                }
            }
        }
        None
    }

    pub(super) fn key_exists_anywhere(&self, key: &str) -> bool {
        let filename = format!("{key}.md");
        self.roots
            .iter()
            .any(|r| r.join(&filename).is_file() || r.join(ARCHIVE_DIR).join(&filename).is_file())
    }
}
