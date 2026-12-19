//! Markdown memory ranking, atomic writes, index repair, and boundary behavior.

use super::super::io::CachedTopic;
use super::super::io::Frontmatter;
use super::super::io::INDEX_BYTE_CAP;
use super::super::io::MAX_KEY_BYTES;
use super::super::*;
use houyicoder_api::memory::MemoryWriteOutcome;
use houyicoder_context::{MemoryEntry, MemoryError, MemoryOrigin, MemoryScope, MemoryType};
use std::collections::HashMap;
use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::metadata;
use std::fs::read_to_string;
use std::fs::remove_dir_all;
use std::fs::write;
use std::fs::{File, FileTimes, OpenOptions};
use std::process::id;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(unix)]
use std::{os::unix::fs::symlink, sync::mpsc::channel, thread};

fn temp_root() -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = temp_dir().join(format!("markdown_memory_test_{seq}_{}", id(),));
    create_dir_all(&dir).expect("create temp root");
    dir
}

fn entry(key: &str, content: &str, source: MemoryType) -> MemoryEntry {
    MemoryEntry::new(key, content, source)
}

#[test]
fn test_rank_orders_frontmatter_hits() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("fox-facts", "the quick brown fox", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    p.write_in_scope(
        entry("cat-facts", "a sleepy cat naps", MemoryType::User),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    // The rank scores frontmatter only. The fox entry matches in both name
    // and description; the cat entry stays listed as a zero-score candidate
    // for the semantic stage rather than being dropped.
    let out = p.rank_candidates("fox", &HashSet::new());
    assert_eq!(out.len(), 2, "zero-score rows stay listed");
    assert_eq!(out[0].key, "fox-facts");
    assert!(
        out[0].score >= 1,
        "a matching row carries its lexical score"
    );
    assert_eq!(out[1].key, "cat-facts");
    assert_eq!(out[1].score, 0);
    remove_dir_all(&root).ok();
}

#[test]
fn test_cache_cap_evicts() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("fox", "fox text", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    {
        let mut cache = p.topic_cache.lock().unwrap();
        for i in 0..520 {
            cache.insert(
                root.join(format!("dummy_{i}.md")),
                CachedTopic {
                    mtime_nanos: 0,
                    byte_len: 0,
                    frontmatter: Frontmatter {
                        name: String::new(),
                        description: String::new(),
                        memory_type: MemoryType::Project,
                        origin: MemoryOrigin::User,
                    },
                    lower_body: "".into(),
                },
            );
        }
    }
    let out = p.rank_candidates("fox", &HashSet::new());
    assert!(!out.is_empty());
    assert!(p.topic_cache.lock().unwrap().len() <= 2);
    remove_dir_all(&root).ok();
}

#[test]
fn test_rank_dedups_already_surfaced() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("fox-facts", "the quick brown fox here", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    // First rank with an empty injected set returns the entry; the caller
    // records its key as injected for the next call.
    let first = p.rank_candidates("fox", &HashSet::new());
    assert_eq!(first.len(), 1);
    let mut injected: HashSet<String> = first.iter().map(|e| e.key.clone()).collect();
    // Second rank with the injected set must not return the entry.
    let second = p.rank_candidates("fox", &injected);
    assert!(second.is_empty(), "an injected entry must be skipped");
    // After a compaction-style reset (empty injected set), the entry is
    // eligible again — the natural reset the assembly scan produces.
    injected.clear();
    let third = p.rank_candidates("fox", &injected);
    assert_eq!(third.len(), 1);
    remove_dir_all(&root).ok();
}

/// A key in the injected set passed to the rank suppresses that entry;
/// clearing the set returns it again. Pins the caller-driven injected contract
/// that replaces in-provider mutable de-dup state.
#[test]
fn test_injected_param_suppresses() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("fox-facts", "the quick brown fox", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    // injected = {fox-facts}: the rank skips it.
    let mut injected = HashSet::new();
    injected.insert("fox-facts".to_string());
    assert!(
        p.rank_candidates("fox", &injected).is_empty(),
        "injected key must be suppressed"
    );
    // Empty injected set: fox returns.
    injected.clear();
    assert_eq!(
        p.rank_candidates("fox", &injected).len(),
        1,
        "cleared injected set must return the entry again"
    );
    remove_dir_all(&root).ok();
}

#[test]
fn test_atomic_write_lands_topic() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("alpha", "alpha fox body", MemoryType::User),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    let topic = root.join("alpha.md");
    let index = root.join(INDEX_FILE);
    assert!(topic.exists(), "topic file must land");
    assert!(index.exists(), "index pointer must land");
    let idx = fs::read_to_string(&index).unwrap();
    assert!(idx.contains("alpha"), "index must reference the key");
    remove_dir_all(&root).ok();
}

#[test]
fn test_identical_add_is_unchanged() {
    let root = temp_root();
    let provider = MarkdownMemoryProvider::new(root.clone());
    let value = entry("stable", "same body", MemoryType::Feedback)
        .with_meta("same description", 0)
        .with_origin(MemoryOrigin::Extractor);
    assert_eq!(
        provider
            .write_in_scope(value.clone(), MemoryScope::Auto, None)
            .unwrap(),
        MemoryWriteOutcome::Created
    );
    let topic = root.join("stable.md");
    let index = root.join(INDEX_FILE);
    let old_time = UNIX_EPOCH + Duration::from_secs(1_000_000);
    for path in [&topic, &index] {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old_time))
            .unwrap();
    }
    assert_eq!(
        provider
            .write_in_scope(value, MemoryScope::Auto, None)
            .unwrap(),
        MemoryWriteOutcome::Unchanged
    );
    assert_eq!(metadata(&topic).unwrap().modified().unwrap(), old_time);
    assert_eq!(
        metadata(&index).unwrap().modified().unwrap(),
        old_time,
        "unchanged saves must not rewrite the derived index"
    );
    assert_eq!(
        read_to_string(&index).unwrap().matches("stable").count(),
        1,
        "unchanged saves must not duplicate index pointers"
    );
    assert_eq!(
        provider
            .write_in_scope(
                entry("stable", "changed body", MemoryType::Feedback)
                    .with_meta("same description", 0)
                    .with_origin(MemoryOrigin::Extractor),
                MemoryScope::Auto,
                None,
            )
            .unwrap(),
        MemoryWriteOutcome::Updated
    );
    let updated_index = fs::read_to_string(&index).unwrap();
    assert_eq!(updated_index.matches("stable").count(), 1);
    assert!(
        updated_index.contains("same description"),
        "the index publishes the summary the caller supplied"
    );
    assert!(
        !updated_index.contains("changed body"),
        "the body's first line is only a fallback, not the row"
    );
    fs::remove_dir_all(&root).ok();
}

#[test]
fn test_add_rejects_bad_key() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    // A traversal key is rejected before any file lands.
    let res = p.write_in_scope(
        entry("../escape", "bad", MemoryType::User),
        MemoryScope::Auto,
        None,
    );
    assert!(matches!(res, Err(MemoryError::InvalidPath(_))));
    assert!(!root.join("../escape.md").exists());
    // The index must not exist either (nothing landed).
    assert!(!root.join(INDEX_FILE).exists());
    remove_dir_all(&root).ok();
}

#[test]
fn test_path_validator_rejects_bad() {
    assert!(matches!(sanitize_key(""), Err(MemoryError::InvalidPath(_))));
    assert!(matches!(
        sanitize_key(".."),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("."),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key(".hidden"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("a/b"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("a\\b"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("C:exploit"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("x\0y"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("MEMORY"),
        Err(MemoryError::InvalidPath(_))
    ));
    // A clean key is accepted.
    assert!(sanitize_key("good-key").is_ok());
    // The length bound admits the limit and rejects one byte past it.
    assert!(sanitize_key(&"k".repeat(MAX_KEY_BYTES)).is_ok());
    assert!(matches!(
        sanitize_key(&"k".repeat(MAX_KEY_BYTES + 1)),
        Err(MemoryError::InvalidPath(_))
    ));
}

/// A control character in the key is rejected: a newline would split the
/// MEMORY.md pointer line mid-entry and the spillover reads as a second
/// valid pointer (index poisoning). Tab and the 0x01-0x1F range too.
#[test]
fn test_sanitize_rejects_control_chars() {
    assert!(matches!(
        sanitize_key("foo\nbar"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("foo\rbar"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("foo\tbar"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("foo\u{1f}bar"),
        Err(MemoryError::InvalidPath(_))
    ));
    assert!(matches!(
        sanitize_key("foo\u{7f}"),
        Err(MemoryError::InvalidPath(_))
    ));
}

/// A decomposed (NFD) key normalizes to its precomposed (NFC) form so
/// both map to one file. A key that is already NFC passes through
/// unchanged.
#[test]
fn test_sanitize_nfc_normalizes() {
    // "é" as e + combining acute (NFD: U+0065 U+0301).
    let nfd = "caf\u{65}\u{301}-rules";
    let out = sanitize_key(nfd).expect("nfd key sanitizes");
    assert_eq!(out, "café-rules", "nfd input collapses to nfc");
    // Already-NFC input is stable.
    let nfc = "café-rules";
    assert_eq!(sanitize_key(nfc).expect("nfc ok"), "café-rules");
    // The on-disk stem of an added NFD-key entry is NFC, so a recall with
    // the NFC key finds it (no NFD/NFC dedup divergence).
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry(nfd, "body", MemoryType::User),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    let found = p
        .show_memory("café-rules")
        .expect("nfc key finds nfd-written entry");
    assert_eq!(found.key, "café-rules", "stored key is the nfc form");
    remove_dir_all(&root).ok();
}

#[test]
fn test_rebuild_index_regenerates() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("alpha", "alpha fox body", MemoryType::User),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    // Wipe the index; rebuild must restore it from topic files only.
    fs::remove_file(root.join(INDEX_FILE)).unwrap();
    p.rebuild_index().unwrap();
    let idx = fs::read_to_string(root.join(INDEX_FILE)).unwrap();
    assert!(idx.contains("alpha"), "rebuild must restore the pointer");
    remove_dir_all(&root).ok();
}

#[test]
fn test_rank_empty_query_returns() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("fox", "fox body", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    assert!(p.rank_candidates("", &HashSet::new()).is_empty());
    assert!(p.rank_candidates("   ", &HashSet::new()).is_empty());
    assert!(
        p.rank_candidates("!!!", &HashSet::new()).is_empty(),
        "punctuation carries no word content"
    );
    remove_dir_all(&root).ok();
}

/// A single CJK char is too short to become a keyword but is a real query;
/// the rank still offers its rows to the semantic stage at score zero
/// instead of dropping the query.
#[test]
fn test_rank_unsplittable_offers_rows() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("tea-order", "how the team orders tea", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    let out = p.rank_candidates("\u{8336}", &HashSet::new());
    assert_eq!(
        out.len(),
        1,
        "an unsplittable query still offers candidates"
    );
    assert_eq!(out[0].key, "tea-order");
    assert_eq!(out[0].score, 0);
    remove_dir_all(&root).ok();
}

#[test]
fn test_rank_empty_root_returns() {
    let root = temp_root().join("nonexistent_subdir");
    let p = MarkdownMemoryProvider::new(root.clone());
    assert!(p.rank_candidates("anything", &HashSet::new()).is_empty());
}

#[test]
fn test_round_trip_preserves_fields() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    let src = MemoryType::Feedback;
    p.write_in_scope(
        entry("round-trip", "the fox feedback here", src).with_origin(MemoryOrigin::PrimaryAgent),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    let out = p.rank_candidates("fox", &HashSet::new());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].key, "round-trip");
    assert_eq!(out[0].memory_type, src);
    // The rank carries metadata only; the body reads back through show.
    let body = p
        .show_memory("round-trip")
        .expect("a ranked key reads back");
    assert_eq!(body.content, "the fox feedback here");
    assert_eq!(body.origin, MemoryOrigin::PrimaryAgent);
    remove_dir_all(&root).ok();
}

/// Successive ranks with an accumulating injected set shrink until
/// exhausted: the second call skips what the first returned; once all
/// matches are injected, the rank is empty.
#[test]
fn test_injected_set_exhausts() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("fox-a", "alpha fox", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    p.write_in_scope(
        entry("fox-b", "bravo fox", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    let mut injected = HashSet::new();
    // First rank lists both fox entries.
    let first = p.rank_candidates("fox", &injected);
    assert_eq!(first.len(), 2);
    injected.extend(first.iter().map(|e| e.key.clone()));
    // Both injected: the rank is empty.
    assert!(
        p.rank_candidates("fox", &injected).is_empty(),
        "all matches injected must return empty"
    );
    // Clear the set: both entries return again.
    injected.clear();
    assert_eq!(p.rank_candidates("fox", &injected).len(), 2);
    remove_dir_all(&root).ok();
}

/// The rank carries no result cap and the injected filter runs before
/// ranking, so entries already in context never crowd out fresh candidates:
/// with five of six injected, the sixth still ranks.
#[test]
fn test_rank_fresh_after_injected() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    for i in 0..6 {
        p.write_in_scope(
            entry(&format!("fox{i}"), "fox body here", MemoryType::Project),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    }
    let mut injected = HashSet::new();
    // First rank lists every candidate; the host caps the selection later.
    let first = p.rank_candidates("fox", &injected);
    assert_eq!(first.len(), 6, "the rank lists every candidate");
    injected.extend(first.iter().take(5).map(|e| e.key.clone()));
    // Second rank must return the one fresh entry, not empty.
    let second = p.rank_candidates("fox", &injected);
    assert_eq!(
        second.len(),
        1,
        "the fresh entry still ranks after five are injected"
    );
    injected.extend(second.iter().map(|e| e.key.clone()));
    // Third rank: all injected, returns empty.
    let third = p.rank_candidates("fox", &injected);
    assert!(third.is_empty(), "all injected must return empty");
    remove_dir_all(&root).ok();
}

/// The index byte cap (25 KB) must cut on a UTF-8 char boundary, not a
/// mid-codepoint byte. CJK content (3 bytes/char) makes a 25000-byte cut
/// land mid-codepoint, and String::truncate panics there. This fills the
/// index past the cap with multi-byte content and asserts no panic.
#[test]
fn test_index_cap_char_boundary() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    // Each entry's index line is ~"[\u{2026}] content" with a 3-byte CJK body,
    // so the index crosses 25 KB on a non-char boundary unless the cap cut
    // walks back to a char boundary.
    let big = "\u{4e2d}".repeat(4000); // 4000 CJK chars = 12000 bytes
    for i in 0..4 {
        p.write_in_scope(
            MemoryEntry {
                key: format!("k{i}"),
                content: big.clone(),
                tokens: 0,
                memory_type: MemoryType::Project,
                description: String::new(),
                mtime_secs: 0,
                origin: MemoryOrigin::User,
                scope: None,
            },
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    }
    // No panic, and the index file is at or under the cap.
    let index = fs::read_to_string(root.join("MEMORY.md")).unwrap();
    assert!(
        index.len() <= INDEX_BYTE_CAP + 200,
        "index {} over cap {}",
        index.len(),
        INDEX_BYTE_CAP
    );
    remove_dir_all(&root).ok();
}

/// When the index exceeds the line cap (200 lines), it must be truncated
/// to the cap and a WARNING tail-note appended. Truncation order: line
/// cap first, then byte cap, then warning.
#[test]
fn test_index_line_cap_warning() {
    let root = temp_root();
    // A small line cap keeps the test fast: each write flushes to disk, so
    // writing hundreds of entries to exceed the production cap of 200 would
    // dominate the suite. The cap logic is the same regardless of the value.
    let p = MarkdownMemoryProvider::with_max_lines(vec![root.clone()], 5);
    // Each entry adds one short line to the index. After the cap fires a
    // WARNING is appended.
    for i in 0..(5 + 3) {
        p.write_in_scope(
            entry(&format!("k{i}"), "short body", MemoryType::Project),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    }
    let index = fs::read_to_string(root.join(INDEX_FILE)).unwrap();
    assert!(
        index.contains("WARNING"),
        "index over line cap must carry a WARNING tail-note"
    );
    assert!(
        index.lines().count() <= 5 + 2,
        "index line count {} must be at most {} + 2 (WARNING line)",
        index.lines().count(),
        5
    );
    remove_dir_all(&root).ok();
}

/// When the index write fails after the topic file has landed, the topic is
/// the source of truth and stays on disk. The index is derived: its failure
/// is drift a later rebuild heals, never grounds to remove the record. The
/// index path is made a directory (rename-over-directory fails on Unix) to
/// force the failure.
#[test]
fn test_broken_index_keeps_topic() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    fs::create_dir(root.join(INDEX_FILE)).unwrap();
    let res = p.write_in_scope(
        entry("alpha", "alpha fox body", MemoryType::User),
        MemoryScope::Auto,
        None,
    );
    assert!(res.is_ok(), "the topic write must still report success");
    let topic = root.join("alpha.md");
    assert!(
        topic.exists(),
        "the topic file must survive an index failure"
    );
    assert!(
        read_to_string(&topic).unwrap().contains("alpha fox body"),
        "the surviving topic must hold the written content"
    );
    remove_dir_all(&root).ok();
}

/// A leftover file under the legacy shared temp name must not block a write.
/// Temp names carry the writer's pid and a sequence number, so no two writers
/// ever target the same temp file; a stale file under the old fixed name is
/// not this writer's to touch. Pre-created as a directory so a write through
/// the legacy name would fail loudly rather than silently write elsewhere.
#[test]
fn test_write_survives_stale_temp() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    fs::create_dir(root.join(".alpha.md.tmp")).unwrap();
    p.write_in_scope(
        entry("alpha", "alpha fox body", MemoryType::User),
        MemoryScope::Auto,
        None,
    )
    .expect("a stale shared temp name must not block the write");
    assert!(root.join("alpha.md").exists(), "the topic must land");
    remove_dir_all(&root).ok();
}

/// The rank over a multi-root provider merges every scope: an entry seeded
/// into each of the user, project, and auto roots is returned together,
/// each row carrying the scope it was found in.
#[test]
fn test_rank_merges_scopes() {
    let user_dir = temp_root();
    let project_dir = temp_root();
    let auto_dir = temp_root();
    // Seed each scope via a single-root provider (add writes to its root).
    MarkdownMemoryProvider::new(user_dir.clone())
        .write_in_scope(
            entry("user-fact", "alpha fox user", MemoryType::User),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    MarkdownMemoryProvider::new(project_dir.clone())
        .write_in_scope(
            entry("project-fact", "bravo fox project", MemoryType::Project),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    MarkdownMemoryProvider::new(auto_dir.clone())
        .write_in_scope(
            entry("auto-fact", "charlie fox auto", MemoryType::Project),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    let p = MarkdownMemoryProvider::new_multi(vec![
        user_dir.clone(),
        project_dir.clone(),
        auto_dir.clone(),
    ]);
    let out = p.rank_candidates("fox", &HashSet::new());
    assert_eq!(out.len(), 3, "the rank must merge all three scopes");
    let scope_by_key: HashMap<&str, &MemoryScope> =
        out.iter().map(|h| (h.key.as_str(), &h.scope)).collect();
    assert_eq!(scope_by_key["user-fact"], &MemoryScope::User);
    assert_eq!(scope_by_key["project-fact"], &MemoryScope::Project);
    assert_eq!(scope_by_key["auto-fact"], &MemoryScope::Auto);
    for d in [user_dir, project_dir, auto_dir] {
        remove_dir_all(&d).ok();
    }
}

/// The same key in two scopes dedups to one row on the rank (newest mtime
/// wins) so the merged result never returns duplicates.
#[test]
fn test_rank_dedups_across_scopes() {
    let user_dir = temp_root();
    let auto_dir = temp_root();
    MarkdownMemoryProvider::new(user_dir.clone())
        .write_in_scope(
            entry("shared", "fox user copy", MemoryType::User),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    MarkdownMemoryProvider::new(auto_dir.clone())
        .write_in_scope(
            entry("shared", "fox auto copy", MemoryType::Project),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    let p = MarkdownMemoryProvider::new_multi(vec![user_dir.clone(), auto_dir.clone()]);
    let out = p.rank_candidates("fox", &HashSet::new());
    assert_eq!(out.len(), 1, "same key across scopes must dedup to one");
    for d in [user_dir, auto_dir] {
        remove_dir_all(&d).ok();
    }
}

/// new_multi drops duplicate root paths (first wins) so a degenerate config
/// where two roots resolve to the same directory scans it once, not twice.
/// Covers both branches of the dedup filter (insert true on first sight,
/// false on the duplicate).
#[test]
fn test_multi_dedups_dup_roots() {
    let user_dir = temp_root();
    let auto_dir = temp_root();
    MarkdownMemoryProvider::new(user_dir.clone())
        .write_in_scope(
            entry("shared", "fox user copy", MemoryType::User),
            MemoryScope::Auto,
            None,
        )
        .unwrap();
    // user_dir passed twice + auto_dir once — the duplicate must drop without
    // panic and without double-scanning (which would only re-find the same
    // key, deduped by the merge HashMap either way).
    let p = MarkdownMemoryProvider::new_multi(vec![
        user_dir.clone(),
        user_dir.clone(),
        auto_dir.clone(),
    ]);
    let out = p.rank_candidates("fox", &HashSet::new());
    assert_eq!(out.len(), 1, "deduped roots still rank the one entry");
    for d in [user_dir, auto_dir] {
        remove_dir_all(&d).ok();
    }
}

/// add on a multi-root provider lands in the last (auto) scope only, so
/// writes do not pollute the user or project scopes.
#[test]
fn test_write_lands_in_auto() {
    let user_dir = temp_root();
    let project_dir = temp_root();
    let auto_dir = temp_root();
    let p = MarkdownMemoryProvider::new_multi(vec![
        user_dir.clone(),
        project_dir.clone(),
        auto_dir.clone(),
    ]);
    p.write_in_scope(
        entry("new-fact", "delta fox", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    assert!(
        auto_dir.join("new-fact.md").exists(),
        "write must land in the last (auto) scope"
    );
    assert!(
        !user_dir.join("new-fact.md").exists(),
        "write must not land in the user scope"
    );
    assert!(
        !project_dir.join("new-fact.md").exists(),
        "write must not land in the project scope"
    );
    for d in [user_dir, project_dir, auto_dir] {
        remove_dir_all(&d).ok();
    }
}

/// rebuild_if_stale self-heals: a topic file written externally (bypassing
/// add, so the index never referenced it) makes the index stale. The check
/// detects the topic is newer than the index and regenerates it, so recall
/// sees the externally-added entry without a manual rebuild.
#[test]
fn test_rebuild_heals_external_edit() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("alpha", "alpha fox", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    // Externally write a second topic, bypassing add (no index update).
    let ext = "---\nname: bravo\ndescription: bravo fox\nsource: project\n---\nbravo fox body\n";
    let ext_path = root.join("bravo.md");
    fs::write(&ext_path, ext).unwrap();
    // Pin bravo.md's mtime strictly ahead of the index so root_is_stale
    // detects it even on filesystems with coarse mtime resolution
    // (overlayfs on CI runners can round to whole seconds).
    let future = SystemTime::now() + Duration::from_secs(5);
    let times = FileTimes::new().set_modified(future);
    // Open with write access: on Windows, set_times maps to SetFileTime,
    // which requires FILE_WRITE_ATTRIBUTES. File::open is GENERIC_READ only
    // and yields Access Denied there; OpenOptions with write(true) includes it.
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(&ext_path)
        .expect("open ext topic for set_times")
        .set_times(times)
        .expect("set ext topic mtime");
    p.rebuild_if_stale().unwrap();
    let idx = fs::read_to_string(root.join(INDEX_FILE)).unwrap();
    assert!(
        idx.contains("bravo"),
        "rebuild_if_stale must pick up the externally-added topic"
    );
    let out = p.rank_candidates("bravo", &HashSet::new());
    assert!(
        out.iter().any(|e| e.key == "bravo"),
        "the rank must surface the healed entry"
    );
    remove_dir_all(&root).ok();
}

/// A tie on mtime resolves by key, so the index a run rebuilds from a store
/// depends on the store contents alone. Two runs must render a byte-identical
/// index: the frozen index rides the static prefix that a resumed session,
/// the fork-extraction runner, and the dream consolidation read, so a
/// read_dir order leak would change the prefix for no content reason.
#[test]
fn test_list_ties_by_key() {
    let root = temp_root();
    // Creation order deliberately differs from key order, so a directory
    // enumeration that leaked into the ranking would not match the expected
    // order by accident.
    for key in ["zulu", "alpha", "mike"] {
        let body =
            format!("---\nname: {key}\ndescription: {key} facts\nsource: project\n---\nbody\n");
        let path = root.join(format!("{key}.md"));
        write(&path, body).unwrap();
        // Set every topic to one fixed mtime: the tie the key must break.
        let times = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1000));
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("open topic for set_times")
            .set_times(times)
            .expect("set topic mtime");
    }
    let first = MarkdownMemoryProvider::new(root.clone());
    let order: Vec<String> = first.list_memories().into_iter().map(|s| s.key).collect();
    assert_eq!(
        order,
        vec!["zulu".to_string(), "mike".to_string(), "alpha".to_string()],
        "mtime ties resolve by key, newest-key first"
    );
    // A second runtime over the same store lists the same order: the
    // enumeration order never leaks into the frozen index text.
    let second = MarkdownMemoryProvider::new(root.clone());
    let rebuilt: Vec<String> = second.list_memories().into_iter().map(|s| s.key).collect();
    assert_eq!(
        order, rebuilt,
        "two runtimes over one store list the same order"
    );
    // The derived index rebuilds from scan_root alone (no merge re-sort), so
    // the sort there needs its own guard: the MEMORY.md lines must resolve
    // the same tie by key, newest key first.
    second.rebuild_index().unwrap();
    let idx = fs::read_to_string(root.join(INDEX_FILE)).unwrap();
    let pos = |k: &str| idx.find(k).expect("key present in the derived index");
    assert!(
        pos("zulu") < pos("mike") && pos("mike") < pos("alpha"),
        "MEMORY.md lines resolve mtime ties by key, newest key first"
    );
    remove_dir_all(&root).ok();
}

/// list_memories returns the frontmatter-only summary for every topic — key,
/// description, source — without reading any body content. Pins the listing
/// path the /memory command uses.
#[test]
fn test_list_memories_frontmatter() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry(
            "build-gate",
            "make check must stay green",
            MemoryType::Project,
        ),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    p.write_in_scope(
        entry("rust-style", "Prefer let chains", MemoryType::User),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    let list = p.list_memories();
    assert_eq!(list.len(), 2);
    let keys: Vec<&str> = list.iter().map(|s| s.key.as_str()).collect();
    assert!(keys.contains(&"build-gate"));
    assert!(keys.contains(&"rust-style"));
    for s in &list {
        assert!(!s.description.is_empty(), "description hook present");
    }
    remove_dir_all(&root).ok();
}

/// A corrupt topic file (unparseable frontmatter) is included in
/// list_memories with a sentinel description instead of being silently
/// dropped. The user sees it in the /memory pane so they know to fix it.
#[test]
fn test_list_includes_corrupt_file() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("good-key", "a valid fact", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    // Write a corrupt topic file (no frontmatter, garbage content).
    write(root.join("broken.md"), "this is not valid frontmatter\n").unwrap();
    let list = p.list_memories();
    assert_eq!(list.len(), 2, "corrupt file included in list");
    let broken = list
        .iter()
        .find(|s| s.key == "broken")
        .expect("corrupt file present in list");
    assert!(
        broken.description.contains("[corrupt"),
        "corrupt file marked with sentinel: {}",
        broken.description
    );
    remove_dir_all(&root).ok();
}

/// show_memory returns the full body (key, content, source) for an existing
/// key, None for an absent key, and None for a traversal key (sanitize_key).
#[test]
fn test_show_memory_body() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry(
            "build-gate",
            "make check must stay green",
            MemoryType::Project,
        ),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    let entry = p.show_memory("build-gate").expect("entry found");
    assert_eq!(entry.key, "build-gate");
    assert!(entry.content.contains("make check must stay green"));
    assert_eq!(entry.memory_type, MemoryType::Project);
    let raw = fs::read_to_string(root.join("build-gate.md")).expect("disk text");
    assert!(raw.contains("type: project\n") && !raw.contains("source:"));
    fs::write(
        root.join("legacy-source.md"),
        "---\nname: legacy-source\ndescription: old format\nsource: feedback\n---\nLegacy body.\n",
    )
    .expect("seed legacy");
    let legacy = p.show_memory("legacy-source").expect("legacy reads");
    assert_eq!(legacy.memory_type, MemoryType::Feedback);
    assert!(p.show_memory("no-such-key").is_none(), "absent key → None");
    assert!(p.show_memory("../escape").is_none(), "traversal key → None");
    remove_dir_all(&root).ok();
}

/// memory_root returns the write root path (the auto scope = last root), so
/// the consolidation dream can locate the directory + place the lock.
#[test]
fn test_memory_root_is_write() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    let got = p.memory_root();
    assert!(
        got.ends_with("memory") || got == root.to_string_lossy(),
        "memory_root is the write root: {got}"
    );
    assert!(!got.is_empty(), "non-empty for a filesystem provider");
    remove_dir_all(&root).ok();
}

/// record_recall_hits increments recall_hits + last_access_ts and persists
/// to the .stats.json sidecar; read_recall_stats reads it back. A second
/// hit on the same key accumulates (2, not 1).
#[test]
fn test_stats_round_trip_accumulates() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.record_recall_hits(&["alpha".to_string(), "bravo".to_string()], None);
    p.record_recall_hits(&["alpha".to_string()], None);
    let stats = p.read_recall_stats();
    let by_key: HashMap<&str, &MemoryRecallStats> =
        stats.iter().map(|s| (s.key.as_str(), s)).collect();
    let alpha = by_key["alpha"];
    assert_eq!(alpha.recall_hits, 2, "alpha hit twice → 2");
    assert!(alpha.last_access_ts > 0, "last_access stamped");
    assert_eq!(by_key["bravo"].recall_hits, 1, "bravo hit once");
    assert_eq!(
        alpha.gate_violations, 0,
        "gate_violations zero until the PreToolUse gate feeds it"
    );
    remove_dir_all(&root).ok();
}

/// A sidecar written before the session lists existed still loads: the four
/// legacy fields parse and the lists arrive empty. A later write from a new
/// session starts from the legacy count, and a second session is the one
/// that grows it.
#[test]
fn test_legacy_stats_read_back() {
    let root = temp_root();
    let legacy = r#"{"lesson-a":{"recall_hits":1,"gate_violations":1,"occurrences":2}}"#;
    write(root.join(".stats.json"), legacy).expect("seed legacy sidecar");
    let p = MarkdownMemoryProvider::new(root.clone());
    let stats = p.read_recall_stats();
    let s = stats
        .iter()
        .find(|s| s.key == "lesson-a")
        .expect("legacy row");
    assert_eq!(s.recall_hits, 1);
    assert_eq!(s.gate_violations, 1);
    assert_eq!(s.occurrences, 2);
    p.write_in_scope(
        entry("lesson-a", "first body", MemoryType::Feedback).with_origin(MemoryOrigin::Extractor),
        MemoryScope::Auto,
        Some("sess-one"),
    )
    .expect("create lands");
    p.write_in_scope(
        entry("lesson-a", "second body", MemoryType::Feedback).with_origin(MemoryOrigin::Extractor),
        MemoryScope::Auto,
        Some("sess-one"),
    )
    .expect("same session updates");
    let after = p.read_recall_stats();
    let s = after.iter().find(|s| s.key == "lesson-a").expect("row");
    assert_eq!(
        s.occurrences, 2,
        "the creating session counts nothing on top of the legacy total"
    );
    p.write_in_scope(
        entry("lesson-a", "third body", MemoryType::Feedback).with_origin(MemoryOrigin::Extractor),
        MemoryScope::Auto,
        Some("sess-two"),
    )
    .expect("second session updates");
    let after = p.read_recall_stats();
    let s = after.iter().find(|s| s.key == "lesson-a").expect("row");
    assert_eq!(s.occurrences, 3, "a second session is new evidence");
    remove_dir_all(&root).ok();
}

/// The stats sidecar is advisory: a missing sidecar yields empty stats
/// (cold restart), and a corrupt sidecar yields empty too — never a panic.
/// This is the no-self-heal/no-invariant contract.
#[test]
fn test_stats_missing_corrupt() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    assert!(
        p.read_recall_stats().is_empty(),
        "missing sidecar → empty stats (cold restart)"
    );
    write(root.join(".stats.json"), "not valid json {{{").unwrap();
    assert!(
        p.read_recall_stats().is_empty(),
        "corrupt sidecar → empty stats, no panic"
    );
    remove_dir_all(&root).ok();
}

/// The sidecar persists across provider instances (cross-process
/// advisory), so a fresh process reads the prior counts rather than zero.
#[test]
fn test_stats_persist_across_instances() {
    let root = temp_root();
    let p1 = MarkdownMemoryProvider::new(root.clone());
    p1.record_recall_hits(&["persisted".to_string()], None);
    let p2 = MarkdownMemoryProvider::new(root.clone());
    let stats = p2.read_recall_stats();
    assert!(
        stats
            .iter()
            .any(|s| s.key == "persisted" && s.recall_hits == 1),
        "a fresh provider instance reads the persisted sidecar"
    );
    remove_dir_all(&root).ok();
}

/// A stats write that cannot land is advisory: the recording call returns
/// without panicking and the counters read back empty.
#[test]
fn test_stats_write_failure() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    create_dir_all(root.join(STATS_FILE)).expect("plant a directory at the sidecar path");
    p.record_recall_hits(&["alpha".to_string()], None);
    assert!(
        p.read_recall_stats().is_empty(),
        "a sidecar that cannot be written reads back empty"
    );
    remove_dir_all(&root).ok();
}

/// A root that cannot be locked skips the advisory stats write instead of
/// blocking or panicking, for both the recall and gate counters.
#[test]
fn test_stats_skip_unlocked_root() {
    let root = temp_root();
    let blocker = root.join("not-a-directory");
    write(&blocker, b"occupied").expect("plant a file as the root");
    let p = MarkdownMemoryProvider::new(blocker);
    p.record_recall_hits(&["alpha".to_string()], None);
    p.record_gate_violation("alpha");
    assert!(
        p.read_recall_stats().is_empty(),
        "no stats land under an unavailable root"
    );
    remove_dir_all(&root).ok();
}

/// A root another writer holds skips the advisory stats write instead of
/// waiting: recall counters must not stall a turn behind a store write.
#[test]
fn test_stats_skip_held_lock() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    let _held = RootLock::acquire(&root).expect("hold the root lock");
    p.record_recall_hits(&["alpha".to_string()], None);
    p.record_gate_violation("alpha");
    assert!(
        p.read_recall_stats().is_empty(),
        "a held root skips the advisory write"
    );
    remove_dir_all(&root).ok();
}

/// Two spellings of one directory collapse to one root: the store reports a
/// key under one scope only, and a multi-root operation claims that
/// directory once rather than waiting on its own second lock.
#[cfg(unix)]
#[test]
fn test_roots_dedup_by_identity() {
    let real = temp_root();
    let holder = temp_root();
    let link = holder.join("link");
    symlink(&real, &link).expect("link the store root");
    let p = MarkdownMemoryProvider::new_multi(vec![link, real.clone(), real.clone()]);
    p.write_in_scope(
        entry("alpha", "alpha body", MemoryType::User),
        MemoryScope::Auto,
        None,
    )
    .unwrap();
    assert_eq!(
        p.scopes_for_key("alpha"),
        vec![MemoryScope::User],
        "one directory is one scope"
    );
    p.rebuild_index().expect("claim the deduped roots once");
    remove_dir_all(&real).ok();
    remove_dir_all(&holder).ok();
}

/// Two spellings of a directory that does not exist yet must still claim one
/// lock. A fresh store cannot resolve them at construction, so identity is
/// taken after the roots are created. Without that step the second claim
/// waits forever on the lock the first claim already holds.
#[cfg(unix)]
#[test]
fn test_fresh_roots_claim_once() {
    let base = temp_root();
    let plain = base.join("b").join("memory");
    let alias = base.join("a").join("..").join("b").join("memory");
    let p = MarkdownMemoryProvider::new_multi(vec![plain, alias]);
    let (tx, rx) = channel();
    thread::spawn(move || {
        tx.send(p.rebuild_index()).expect("report the rebuild");
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(outcome) => assert!(outcome.is_ok(), "the rebuild must land: {outcome:?}"),
        Err(_) => panic!("a fresh store with two spellings of one root must not deadlock"),
    }
    remove_dir_all(&base).ok();
}

/// A topic whose frontmatter does not parse is skipped by the rank instead
/// of failing the whole scan, so one corrupt file does not blind recall.
#[test]
fn test_rank_skips_corrupt_topic() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("good", "alpha body", MemoryType::Project),
        MemoryScope::Auto,
        None,
    )
    .expect("seed a readable topic");
    write(root.join("bad.md"), "not a topic").expect("seed a corrupt file");
    let hits = p.rank_candidates("alpha", &HashSet::new());
    assert_eq!(hits.len(), 1, "the corrupt file is skipped");
    assert_eq!(hits[0].key, "good");
    remove_dir_all(&root).ok();
}

/// A dream update after an extractor write keeps the occurrence count at
/// one, so the dream's rewrite does not fake a second user session.
#[test]
fn test_dream_update_keeps_count() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("lesson", "first body", MemoryType::Feedback).with_origin(MemoryOrigin::Extractor),
        MemoryScope::Auto,
        None,
    )
    .expect("extractor creates");
    p.write_in_scope(
        entry("lesson", "dream body", MemoryType::Feedback).with_origin(MemoryOrigin::Dream),
        MemoryScope::Auto,
        None,
    )
    .expect("dream updates");
    let stats = p.read_recall_stats();
    let s = stats.iter().find(|s| s.key == "lesson").expect("stats");
    assert_eq!(s.occurrences, 1, "a dream rewrite never grows the count");
    remove_dir_all(&root).ok();
}

/// Writes from one user session count once, however many times the
/// extractor refreshes the same topic inside that session.
#[test]
fn test_same_session_counts_once() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    for body in ["a", "b", "c"] {
        p.replace_in_scope(
            entry("lesson", body, MemoryType::Feedback).with_origin(MemoryOrigin::Extractor),
            MemoryScope::Auto,
            &[],
            Some("sess-a"),
        )
        .expect("extractor update");
    }
    let stats = p.read_recall_stats();
    let s = stats.iter().find(|s| s.key == "lesson").expect("stats");
    assert_eq!(s.occurrences, 1, "one session counts once");
    remove_dir_all(&root).ok();
}

/// Sessions alternate and the count follows the distinct sessions, not
/// the number of writes.
#[test]
fn test_interleaved_sessions_dedup() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    for (body, session) in [("a", "sess-a"), ("b", "sess-b"), ("c", "sess-a")] {
        p.replace_in_scope(
            entry("lesson", body, MemoryType::Feedback).with_origin(MemoryOrigin::Extractor),
            MemoryScope::Auto,
            &[],
            Some(session),
        )
        .expect("extractor update");
    }
    let stats = p.read_recall_stats();
    let s = stats.iter().find(|s| s.key == "lesson").expect("stats");
    assert_eq!(s.occurrences, 2, "two distinct sessions count twice");
    remove_dir_all(&root).ok();
}

/// The dedup list holds only the newest window of sessions, so a long
/// history cannot grow the sidecar without bound.
#[test]
fn test_session_window_bounded() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    for i in 0..17 {
        let session = format!("sess-{i}");
        let body = format!("body {i}");
        p.replace_in_scope(
            entry("lesson", &body, MemoryType::Feedback).with_origin(MemoryOrigin::Extractor),
            MemoryScope::Auto,
            &[],
            Some(&session),
        )
        .expect("extractor update");
    }
    let stats = p.read_recall_stats();
    let s = stats.iter().find(|s| s.key == "lesson").expect("stats");
    assert_eq!(s.occurrences, 17, "each distinct session counted");
    let text = read_to_string(root.join(".stats.json")).expect("sidecar");
    let record: serde_json::Value = serde_json::from_str(&text).expect("json");
    let list = record["lesson"]["occurrence_sessions"]
        .as_array()
        .expect("list");
    assert_eq!(list.len(), 16, "the window keeps sixteen sessions");
    remove_dir_all(&root).ok();
}

/// Recall hits count once per session: one session recalling ten times
/// adds one hit; eight sessions each recalling once add eight.
#[test]
fn test_recall_counts_per_session() {
    let root = temp_root();
    let p = MarkdownMemoryProvider::new(root.clone());
    p.write_in_scope(
        entry("alpha", "body", MemoryType::Feedback),
        MemoryScope::Auto,
        None,
    )
    .expect("seed");
    for _ in 0..10 {
        p.record_recall_hits(&["alpha".to_string()], Some("sess-a"));
    }
    for i in 0..8 {
        let session = format!("sess-{i}");
        p.record_recall_hits(&["alpha".to_string()], Some(&session));
    }
    let stats = p.read_recall_stats();
    let s = stats.iter().find(|s| s.key == "alpha").expect("stats");
    assert_eq!(s.recall_hits, 9, "one per session, not per recall");
    remove_dir_all(&root).ok();
}
