use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::*;
use crate::descriptor::{NameSource, PromptCoverage};
use crate::ids::EventId;
use fs::File;
use std::cmp::Reverse;
use std::env::temp_dir;
use std::process::id;

/// Stamp a log's mtime to N seconds ago. Last-active reads the log mtime, so
/// a store built inside one second leaves every session equally recent and no
/// assertion can tell one order from another.
fn age(path: &Path, secs_ago: u64) {
    let t = SystemTime::now() - Duration::from_secs(secs_ago);
    File::options()
        .write(true)
        .open(path)
        .expect("open to age")
        .set_modified(t)
        .expect("set mtime");
}

fn temp_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = temp_dir().join(format!("houyi-session-class-{}-{}-{}", tag, id(), nanos));
    fs::create_dir_all(&root).unwrap();
    root
}

fn spawned_by() -> SessionProvenance {
    SessionProvenance::SpawnedBy {
        parent_session_id: "parent".to_string(),
        subagent_type: "explore".to_string(),
        task_id: "task".to_string(),
    }
}

fn descriptor(provenance: SessionProvenance) -> SessionDescriptor {
    SessionDescriptor {
        name: None,
        name_source: NameSource::Auto,
        cwd: "/tmp".to_string(),
        model: "test-model".to_string(),
        provenance,
        version: "0.0.0".to_string(),
        created_at: 1,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        prompt_coverage: PromptCoverage::Unknown,
    }
}

fn write_session(
    root: &Path,
    sid: SessionId,
    log: bool,
    provenance: Option<SessionProvenance>,
) -> PathBuf {
    write_session_named(root, &sid.to_string(), log, provenance)
}

fn write_session_named(
    root: &Path,
    name: &str,
    log: bool,
    provenance: Option<SessionProvenance>,
) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    if log {
        fs::write(dir.join("log.jsonl"), "{}\n").unwrap();
    }
    if let Some(provenance) = provenance {
        let bytes = serde_json::to_vec(&descriptor(provenance)).unwrap();
        fs::write(dir.join("session.json"), bytes).unwrap();
    }
    dir
}

/// Rewrite a directory's log so its first record is the delegation a child
/// writes at the boundary that opens it. The record is serialized from the
/// type production writes, so a change to that shape reaches this test. The
/// timestamp is in the unit the log records, milliseconds.
fn write_delegated_head(dir: &Path, parent: &str, ts_ms: u64) {
    let entry = SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: ts_ms,
        prev_hash: None,
        event: SessionEvent::ChildDelegated {
            parent_session_id: parent.to_string(),
            subagent_type: "explore".to_string(),
        },
    };
    let line = serde_json::to_string(&entry).unwrap();
    fs::write(dir.join(LOG_FILE), format!("{line}\n")).unwrap();
}

fn parent_link(parent: &str, created_at_secs: u64) -> ParentLink {
    ParentLink {
        parent_session_id: parent.to_string(),
        subagent_type: "explore".to_string(),
        created_at_secs,
    }
}

/// The start is read from the log head whatever the first record is, and a
/// session with no log has no start rather than a zero one.
#[test]
fn test_started_at_reads_head() {
    let root = temp_root("started");
    let sid = SessionId::new();
    let dir = write_session(&root, sid, false, None);
    let entry = SessionLogEntry {
        id: EventId::new(),
        session: sid,
        ts: 1_700_000_000_500,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: "first task".to_string(),
        },
    };
    let line = serde_json::to_string(&entry).unwrap();
    fs::write(dir.join(LOG_FILE), format!("{line}\n")).unwrap();
    assert_eq!(session_started_at(&root, sid), Some(1_700_000_000));
    assert_eq!(
        session_started_at(&root, SessionId::new()),
        None,
        "no log means no start"
    );
}

#[test]
fn test_classify_user_needs_descriptor() {
    assert_eq!(classify(true, None, None), SessionClass::LogOnly);
    assert_eq!(
        classify(true, Some(&SessionProvenance::Fresh), None),
        SessionClass::User
    );
    assert_eq!(
        classify(true, Some(&spawned_by()), None),
        SessionClass::SubAgent
    );
    assert_eq!(
        classify(
            true,
            Some(&SessionProvenance::ResumedFromExport {
                source_session_id: "exported".to_string(),
            }),
            None
        ),
        SessionClass::User
    );
}

/// A child whose descriptor never landed is still a child: the delegation its
/// log opens with names the parent, so it is not counted or listed among the
/// user's own sessions. A log that names no parent stays unowned.
#[test]
fn test_classify_log_parent_child() {
    assert_eq!(
        classify(true, None, Some(&parent_link("p", 0))),
        SessionClass::SubAgent
    );
    assert_eq!(classify(true, None, None), SessionClass::LogOnly);
}

/// The descriptor decides when it is there, and it cannot contradict the log: a
/// delegation reaches both at one boundary, from the same facts. The rule is
/// stated for the pair anyway, so a reader need not know that to read it.
#[test]
fn test_classify_descriptor_outranks_log() {
    assert_eq!(
        classify(
            true,
            Some(&SessionProvenance::Fresh),
            Some(&parent_link("p", 0))
        ),
        SessionClass::User
    );
}

#[test]
fn test_classify_no_log_shell() {
    assert_eq!(classify(false, None, None), SessionClass::Shell);
    assert_eq!(
        classify(false, Some(&SessionProvenance::Fresh), None),
        SessionClass::Shell
    );
    assert_eq!(
        classify(false, Some(&spawned_by()), None),
        SessionClass::Shell
    );
    assert_eq!(
        classify(false, None, Some(&parent_link("p", 0))),
        SessionClass::Shell,
        "a delegation in a log that is not there is not a session"
    );
}

#[test]
fn test_scan_classifies_every_dir() {
    let root = temp_root("scan");
    let user = write_session(
        &root,
        SessionId::new(),
        true,
        Some(SessionProvenance::Fresh),
    );
    let child = write_session(&root, SessionId::new(), true, Some(spawned_by()));
    // The same delegation the descriptor already names, written into the log too:
    // a reader that opens every log would carry it twice.
    write_delegated_head(&child, "parent", 0);
    let left = write_session(&root, SessionId::new(), true, None);
    let shell = write_session(&root, SessionId::new(), false, None);
    let shell_with_descriptor = write_session(
        &root,
        SessionId::new(),
        false,
        Some(SessionProvenance::Fresh),
    );
    // A child whose descriptor never landed: its own log names the parent, and
    // the second that record carries is the one a repair writes as the
    // child's creation second.
    let delegated = write_session(&root, SessionId::new(), true, None);
    write_delegated_head(&delegated, "parent", 1_700_000_042_123);
    let store = root.join(".cas");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("ab.bin"), b"x").unwrap();
    fs::create_dir_all(root.join("index")).unwrap();

    let entries = scan_sessions(&root);
    let class_of = |dir: &Path| entries.iter().find(|e| e.path == dir).map(|e| e.class);
    assert_eq!(entries.len(), 6, "non-session directories must be skipped");
    assert_eq!(class_of(&user), Some(SessionClass::User));
    assert_eq!(class_of(&child), Some(SessionClass::SubAgent));
    assert_eq!(class_of(&left), Some(SessionClass::LogOnly));
    assert_eq!(class_of(&shell), Some(SessionClass::Shell));
    assert_eq!(
        class_of(&delegated),
        Some(SessionClass::SubAgent),
        "a child with no descriptor reads the parent from its log"
    );
    assert_eq!(
        class_of(&shell_with_descriptor),
        Some(SessionClass::Shell),
        "a descriptor with no log is a shell"
    );
    let shell_with_descriptor = entries
        .iter()
        .find(|e| e.path == shell_with_descriptor)
        .unwrap();
    assert!(
        shell_with_descriptor.descriptor.is_none(),
        "a shell's descriptor is not read: the class does not depend on it"
    );
    let child = entries.iter().find(|e| e.path == child).unwrap();
    assert!(
        child.parent.is_none(),
        "a descriptor that answers the lineage leaves the log unread"
    );
    let delegated = entries.iter().find(|e| e.path == delegated).unwrap();
    assert_eq!(
        delegated.parent,
        Some(parent_link("parent", 1_700_000_042)),
        "the parent is carried with the record's second, not its millisecond"
    );
    assert!(
        entries
            .iter()
            .find(|e| e.path == left)
            .unwrap()
            .parent
            .is_none(),
        "a log that names no parent carries none"
    );
    assert_eq!(entries.iter().filter(|e| e.is_user_session()).count(), 1);
    assert!(entries.iter().all(|e| e.last_active > 0));
    fs::remove_dir_all(&root).unwrap();
}

/// A directory named in the legacy spelling is one the id cannot rebuild: the
/// sid prints as a UUID, so a caller holding only the sid looks in a directory
/// that is not there. The entry carries the scanned path and the descriptor for
/// that reason, and a legacy store still yields resumable rows.
#[test]
fn test_entry_carries_scanned_path() {
    const LEGACY: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let root = temp_root("legacy");
    let dir = write_session_named(&root, LEGACY, true, Some(SessionProvenance::Fresh));
    let entries = scan_sessions(&root);
    assert_eq!(entries.len(), 1, "a legacy directory name is a session id");
    let entry = &entries[0];
    assert_eq!(entry.class, SessionClass::User);
    assert_eq!(entry.path, dir);
    assert_ne!(
        entry.path,
        root.join(entry.sid.to_string()),
        "the legacy spelling is not the sid's display form"
    );
    assert!(
        entry.descriptor.is_some(),
        "the descriptor read while classifying is carried"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// The id's other spelling is its exact inverse, so a reader can name the
/// directory a pre-uuid store wrote from the id alone.
#[test]
fn test_ulid_name_roundtrips() {
    const LEGACY: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let sid = SessionId::from_display_string(LEGACY).unwrap();
    assert_eq!(sid.ulid_name(), LEGACY, "the spelling round-trips");
    assert_ne!(sid.ulid_name(), sid.to_string());
    let fresh = SessionId::new();
    assert_eq!(
        SessionId::from_display_string(&fresh.ulid_name()),
        Some(fresh),
        "a uuid's ulid spelling parses back to the same id"
    );
}

/// A store opened through the id finds the directory whichever spelling it
/// was written in, and a store with neither gets the display form, which is
/// where a new session is written.
#[test]
fn test_session_dir_resolves_spelling() {
    let root = temp_root("resolve");
    let legacy = SessionId::from_display_string("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
    let dir = write_session(&root, legacy, true, Some(SessionProvenance::Fresh));
    assert_eq!(
        session_dir(&root, legacy),
        dir,
        "only the ulid spelling exists, so that is the session"
    );

    let both = SessionId::from_display_string("01BX5ZZKBKACTAV9WEVGEMMVRZ").unwrap();
    write_session_named(&root, &both.ulid_name(), true, None);
    let display = write_session(&root, both, true, Some(SessionProvenance::Fresh));
    assert_eq!(
        session_dir(&root, both),
        display,
        "the display form wins when both are on disk"
    );

    let absent = SessionId::new();
    assert_eq!(
        session_dir(&root, absent),
        root.join(absent.to_string()),
        "with nothing on disk the display form is the target for a write"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// The bounded listing is the top of the full scan's order rather than a
/// different answer: with the limit at or above the number of user sessions it
/// returns the same ids in the same order, and no non-user directory takes a
/// slot in either. Each session is aged to its own second, so the newest is
/// decided by the store rather than by the tie between three writes.
#[test]
fn test_recent_matches_scan_order() {
    let root = temp_root("recent");
    for secs in [30, 20, 10] {
        let dir = write_session(
            &root,
            SessionId::new(),
            true,
            Some(SessionProvenance::Fresh),
        );
        age(&dir.join(LOG_FILE), secs);
    }
    let child = write_session(&root, SessionId::new(), true, Some(spawned_by()));
    age(&child.join(LOG_FILE), 1);
    let delegated = write_session(&root, SessionId::new(), true, None);
    write_delegated_head(&delegated, "parent", 0);
    age(&delegated.join(LOG_FILE), 1);
    write_session(&root, SessionId::new(), true, None);
    write_session(&root, SessionId::new(), false, None);

    let mut full: Vec<SessionEntry> = scan_sessions(&root)
        .into_iter()
        .filter(SessionEntry::is_user_session)
        .collect();
    full.sort_by_key(|entry| Reverse(entry.last_active));

    let bounded = recent_user_sessions(&root, full.len());
    assert_eq!(
        bounded.len(),
        3,
        "two children, a log-only dir and a shell are not rows"
    );
    assert_eq!(
        bounded.iter().map(|e| e.sid).collect::<Vec<_>>(),
        full.iter().map(|e| e.sid).collect::<Vec<_>>(),
        "the bounded walk returns the top of the same order"
    );
    assert_ne!(
        bounded[0].last_active, bounded[2].last_active,
        "the order assertion is about the newest session, not a tie"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// The limit bounds the result, and it is applied after the class: a store
/// holding more sessions than the limit returns exactly the limit, and a
/// caller asking for none gets none.
#[test]
fn test_recent_stops_at_limit() {
    let root = temp_root("limit");
    for _ in 0..4 {
        write_session(
            &root,
            SessionId::new(),
            true,
            Some(SessionProvenance::Fresh),
        );
    }
    let got = recent_user_sessions(&root, 2);
    assert_eq!(got.len(), 2, "the limit bounds the result");
    assert!(got.iter().all(SessionEntry::is_user_session));
    assert!(
        recent_user_sessions(&root, 0).is_empty(),
        "a limit of zero is an upper bound like any other"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// One session can hold both spellings on disk at once: each directory is a
/// real directory with real files, so the scan reports both. Merging the two
/// is the store's cleanup job, not a reader's, and the resolver's
/// display-first rule is what stops a writer from making a third.
#[test]
fn test_scan_reports_both_spellings() {
    const LEGACY: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    let root = temp_root("dupe");
    let sid = SessionId::from_display_string(LEGACY).unwrap();
    write_session_named(&root, LEGACY, true, Some(SessionProvenance::Fresh));
    write_session(&root, sid, true, Some(SessionProvenance::Fresh));

    let entries = scan_sessions(&root);
    assert_eq!(entries.len(), 2, "two directories are two entries");
    assert!(
        entries.iter().all(|entry| entry.sid == sid),
        "both entries are the same session"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// A page continues below the last entry it returned, so a caller that bounds
/// its work per launch still walks the whole store over several launches, and
/// two pages never hand out the same session.
#[test]
fn test_session_page_continues_below() {
    let root = temp_root("page");
    let mut created = Vec::new();
    for _ in 0..4 {
        let sid = SessionId::new();
        write_session(&root, sid, true, Some(SessionProvenance::Fresh));
        created.push(sid);
    }
    let first = session_page(&root, None, 2);
    assert_eq!(first.len(), 2);
    let last = first.last().expect("a page holds its entries");
    let cursor = PageCursor {
        last_active: last.last_active,
        sid: last.sid,
    };
    let rest = session_page(&root, Some(cursor), 2);
    assert_eq!(rest.len(), 2);
    let mut seen: Vec<SessionId> = first.iter().chain(rest.iter()).map(|e| e.sid).collect();
    seen.sort();
    created.sort();
    assert_eq!(seen, created, "two pages cover the store without repeats");
    let end = rest.last().expect("a page holds its entries");
    assert!(
        session_page(
            &root,
            Some(PageCursor {
                last_active: end.last_active,
                sid: end.sid,
            }),
            2
        )
        .is_empty()
    );
    fs::remove_dir_all(&root).unwrap();
}

/// A page orders by activity, and two sessions active in the same second are
/// still ordered, so a page boundary inside that second advances.
#[test]
fn test_session_page_orders_activity() {
    let root = temp_root("page-order");
    let old = SessionId::new();
    let path = write_session(&root, old, true, Some(SessionProvenance::Fresh));
    age(&path.join("log.jsonl"), 3600);
    let fresh = SessionId::new();
    write_session(&root, fresh, true, Some(SessionProvenance::Fresh));
    let page = session_page(&root, None, 8);
    assert_eq!(
        page.iter().map(|entry| entry.sid).collect::<Vec<_>>(),
        vec![fresh, old],
        "the newest session opens the walk"
    );
    let tied = PageCursor {
        last_active: page[1].last_active,
        sid: page[1].sid,
    };
    assert!(session_page(&root, Some(tied), 8).is_empty());
    fs::remove_dir_all(&root).unwrap();
}

/// A page member that holds no log is classified without a descriptor read
/// and still named in the page, so a caller counting what it walked sees the
/// shell directories too.
#[test]
fn test_session_page_lists_shells() {
    let root = temp_root("page-shell");
    let sid = SessionId::new();
    write_session(&root, sid, false, None);
    let page = session_page(&root, None, 8);
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].class, SessionClass::Shell);
    assert!(page[0].descriptor.is_none());
    fs::remove_dir_all(&root).unwrap();
}

/// A session no process ever opened has no lock file, so a probe reads it as
/// free and must not leave the file it looked for behind.
#[test]
fn test_lock_state_fresh_session() {
    let root = temp_root("lock-free");
    let sid = SessionId::new();
    fs::create_dir_all(session_dir(&root, sid)).unwrap();
    assert_eq!(session_lock_state(&root, sid), SessionLockState::Free);
    assert!(
        !session_dir(&root, sid).join(LOCK_FILE).exists(),
        "the probe creates nothing"
    );
    fs::remove_dir_all(&root).unwrap();
}

/// A second handle on the same lock file sees the first holder, and sees the
/// session free again once that holder drops.
#[test]
fn test_lock_state_sees_holder() {
    let root = temp_root("lock-held");
    let sid = SessionId::new();
    let dir = session_dir(&root, sid);
    fs::create_dir_all(&dir).unwrap();
    let held = create_lock_file(&dir.join(LOCK_FILE)).unwrap();
    held.try_lock().unwrap();
    assert_eq!(session_lock_state(&root, sid), SessionLockState::Held);
    drop(held);
    assert_eq!(session_lock_state(&root, sid), SessionLockState::Free);
    fs::remove_dir_all(&root).unwrap();
}

/// A lock file that cannot be opened as a file leaves the state unknown, and
/// an unknown lock must read as taken rather than free.
#[test]
fn test_lock_state_unreadable_lock() {
    let root = temp_root("lock-unreadable");
    let sid = SessionId::new();
    let dir = session_dir(&root, sid);
    fs::create_dir_all(dir.join(LOCK_FILE)).unwrap();
    assert_eq!(session_lock_state(&root, sid), SessionLockState::Unreadable);
    fs::remove_dir_all(&root).unwrap();
}

/// An acquired guard holds the lock until it drops, which is what lets a
/// caller cover a whole removal rather than probe a moment.
#[test]
fn test_lock_guard_holds_lock() {
    let root = temp_root("lock-guard");
    let sid = SessionId::new();
    fs::create_dir_all(session_dir(&root, sid)).unwrap();
    let guard = match try_session_lock(&root, sid) {
        SessionLockOutcome::Acquired(guard) => guard,
        _ => panic!("the first attempt takes the lock"),
    };
    assert_eq!(
        session_lock_state(&root, sid),
        SessionLockState::Held,
        "a held guard reads as held to a probe"
    );
    drop(guard);
    assert_eq!(
        session_lock_state(&root, sid),
        SessionLockState::Free,
        "the lock is free again once the guard drops"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn test_lock_absent_without_dir() {
    let root = temp_root("lock-absent");
    let sid = SessionId::new();
    let outcome = try_session_lock(&root, sid);
    assert!(
        matches!(outcome, SessionLockOutcome::Absent),
        "a missing session directory reads as absent, not as an unreadable lock"
    );
}

/// The walk stops when the visitor returns Break.
#[test]
fn test_walk_stops_on_break() {
    let root = temp_root("walk-break");
    for _ in 0..4 {
        write_session(
            &root,
            SessionId::new(),
            true,
            Some(SessionProvenance::Fresh),
        );
    }
    let mut count = 0;
    walk_recent_user_sessions(&root, 10, |_entry| {
        count += 1;
        if count >= 2 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    assert_eq!(count, 2, "the walk stops when Break is returned");
    fs::remove_dir_all(&root).unwrap();
}

/// The walk respects the max_entries limit.
#[test]
fn test_walk_respects_limit() {
    let root = temp_root("walk-limit");
    for _ in 0..4 {
        write_session(
            &root,
            SessionId::new(),
            true,
            Some(SessionProvenance::Fresh),
        );
    }
    let mut count = 0;
    walk_recent_user_sessions(&root, 2, |_| {
        count += 1;
        ControlFlow::Continue(())
    });
    assert_eq!(count, 2, "the limit bounds the walk");
    fs::remove_dir_all(&root).unwrap();
}
