//! Delete-path tests for the markdown memory provider: auto-scope delete
//! (the dream's prune), scoped delete routing (the /memory pane forget), and
//! stats-sidecar pruning on delete. Split out of the main test module so that
//! file stays under the file-size gate. Like the scope_tests split: each
//! split file carries its own temp_root + entry helpers.

use super::super::*;
use houyicoder_context::MemoryScope;
use houyicoder_context::MemoryType;
use houyicoder_context::{MemoryEntry, MemoryError, MemoryOrigin};
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::remove_file;
use std::path::PathBuf;
use std::process::id;
use std::sync::atomic::{AtomicU64, Ordering};

fn temp_root() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = temp_dir().join(format!("markdown_memory_delete_test_{seq}_{}", id(),));
    create_dir_all(&dir).expect("create temp root");
    dir
}

fn entry(key: &str, content: &str, source: MemoryType) -> MemoryEntry {
    MemoryEntry::new(key, content, source).with_origin(MemoryOrigin::Extractor)
}

/// delete_memory removes the topic file and regenerates the index so the
/// pointer disappears. Recall no longer returns the deleted key. Deleting an
/// absent key returns NotFound; deleting a traversal key is rejected.
#[test]
fn test_delete_removes_topic_index() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("keep-me", "a fact to keep", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    p.write_in_scope(
        entry("prune-me", "a stale fact to prune", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    assert_eq!(
        p.list_memories().len(),
        2,
        "both entries listed before delete"
    );
    p.delete_memory("prune-me", MemoryOrigin::Dream)
        .expect("delete succeeds");
    assert!(!root.join("prune-me.md").exists(), "topic file removed");
    assert!(
        root.join("keep-me.md").exists(),
        "unrelated topic untouched"
    );
    let keys: Vec<String> = p.list_memories().into_iter().map(|s| s.key).collect();
    assert!(
        !keys.contains(&"prune-me".to_string()),
        "deleted key no longer listed (index regenerated)"
    );
    assert!(
        keys.contains(&"keep-me".to_string()),
        "unrelated key still listed"
    );
    assert!(
        p.show_memory("prune-me").is_none(),
        "deleted key no longer readable"
    );
    assert!(
        matches!(
            p.delete_memory("prune-me", MemoryOrigin::Dream),
            Err(MemoryError::NotFound)
        ),
        "deleting an absent key returns NotFound"
    );
    assert!(
        matches!(
            p.delete_memory("../escape", MemoryOrigin::Dream),
            Err(MemoryError::InvalidPath(_))
        ),
        "traversal key rejected before any fs op"
    );
    remove_dir_all(&root).ok();
}

/// delete_memory_in_scope routes the delete to the matching root: forgetting
/// a project-scope row deletes the project-root file, and an auto-scope
/// delete of a key that lives only in project returns NotFound (no silent
/// auto fallback that would mask the missing explicit original).
#[test]
fn test_delete_routes_by_scope() {
    let user_dir = temp_root();
    let project_dir = temp_root();
    let auto_dir = temp_root();
    let p = MarkdownMemoryProvider::new_multi(vec![
        user_dir.clone(),
        project_dir.clone(),
        auto_dir.clone(),
    ]);
    p.write_in_scope(
        entry("proj-fact", "a project-scoped fact", MemoryType::Project),
        MemoryScope::Project,
        None,
    )
    .unwrap();
    assert!(
        project_dir.join("proj-fact.md").exists(),
        "seeded in project root"
    );
    // Forgetting with the project scope deletes the project-root file.
    p.delete_memory_in_scope("proj-fact", MemoryScope::Project, MemoryOrigin::User)
        .expect("scoped delete succeeds");
    assert!(
        !project_dir.join("proj-fact.md").exists(),
        "project root file removed"
    );
    // Forgetting the same key from the auto scope returns NotFound: the key
    // is not in the auto root. A silent auto fallback would have masked the
    // missing explicit original — the bug this routing fixes.
    assert!(
        matches!(
            p.delete_memory_in_scope("proj-fact", MemoryScope::Auto, MemoryOrigin::User),
            Err(MemoryError::NotFound)
        ),
        "auto-scope delete of a project-only key must NotFound, not silently no-op"
    );
    for d in [user_dir, project_dir, auto_dir] {
        remove_dir_all(&d).ok();
    }
}

/// delete_memory prunes the stats sidecar entry so it does not grow
/// monotonically with deleted memories (the dream prunes stale entries;
/// their stats rows must not linger + slow the hot-path record_recall_hits).
#[test]
fn test_delete_prunes_stats_sidecar() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("doomed", "a fact to delete", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    p.record_recall_hits(&["doomed".to_string()], None);
    assert!(
        p.read_recall_stats().iter().any(|s| s.key == "doomed"),
        "stats recorded before delete"
    );
    p.delete_memory("doomed", MemoryOrigin::Dream).unwrap();
    assert!(
        !p.read_recall_stats().iter().any(|s| s.key == "doomed"),
        "stats entry pruned on delete (no monotonic growth)"
    );
    remove_dir_all(&root).ok();
}

/// A delete that fails for a reason other than a missing topic reports the
/// failure instead of claiming success.
#[test]
fn test_delete_reports_unexpected_error() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    create_dir_all(root.join("blocked.md")).expect("plant a directory at the topic path");
    assert!(
        matches!(
            p.delete_memory("blocked", MemoryOrigin::Dream),
            Err(MemoryError::Io)
        ),
        "a topic path that is not a regular file must report Io"
    );
    remove_dir_all(&root).ok();
}

/// A delete whose index rebuild fails still reports success: the topic is
/// gone and the derived index heals on the next rebuild.
#[test]
fn test_delete_survives_broken_index() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("doomed", "a fact to delete", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    remove_file(root.join(INDEX_FILE)).unwrap();
    create_dir_all(root.join(INDEX_FILE)).expect("plant a directory at the index path");
    p.delete_memory("doomed", MemoryOrigin::Dream)
        .expect("the delete succeeds despite the broken index");
    assert!(!root.join("doomed.md").exists(), "topic removed");
    remove_dir_all(&root).ok();
}

/// A background requester cannot delete a topic the user or the primary
/// agent wrote, while a foreground requester on the same path can.
#[test]
fn test_delete_origin_guard() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        MemoryEntry::new("user-note", "user text", MemoryType::User)
            .with_origin(MemoryOrigin::User),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    p.write_in_scope(
        MemoryEntry::new("agent-note", "agent text", MemoryType::Feedback)
            .with_origin(MemoryOrigin::PrimaryAgent),
        MemoryScope::Auto,
        None,
    )
    .unwrap();

    assert!(matches!(
        p.delete_memory("user-note", MemoryOrigin::Dream),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(root.join("user-note.md").is_file());

    assert!(matches!(
        p.delete_memory("agent-note", MemoryOrigin::Dream),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(root.join("agent-note.md").is_file());

    p.delete_memory("agent-note", MemoryOrigin::PrimaryAgent)
        .expect("a foreground requester deletes its own topic");
    assert!(!root.join("agent-note.md").exists());
    assert!(matches!(
        p.delete_memory_in_scope("user-note", MemoryScope::Auto, MemoryOrigin::Dream),
        Err(MemoryError::InvalidPath(_))
    ));
    p.delete_memory_in_scope("user-note", MemoryScope::Auto, MemoryOrigin::User)
        .expect("scoped delete succeeds");
    assert!(!root.join("user-note.md").exists());
    remove_dir_all(&root).ok();
}
