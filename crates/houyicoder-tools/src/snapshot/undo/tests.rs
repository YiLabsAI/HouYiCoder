//! Tests for the undo history adapter that bridges the runner port to the
//! shared undo stack and snapshot store.

use std::env;
use std::fs;
use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::PathBuf;
use std::process::id;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::SnapshotStore;
use super::SnapshotUndo;
use super::UndoStack;
use houyicoder_api::undo::UndoHistory;
use houyicoder_api::undo::UndoOutcome;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::timeout;

use super::super::SnapshotAuditSink;
use super::super::UndoEntry;

/// Records prune passes so the test can observe delegation and completion.
struct RecordingAudit {
    pruned: AtomicUsize,
    wake: Notify,
}

impl SnapshotAuditSink for RecordingAudit {
    fn snapshot_created(&self, _entry: &UndoEntry) {}
    fn snapshot_pruned(&self, _removed: usize) {
        self.pruned.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_one();
    }
    fn undo_applied(&self, _entry: &UndoEntry) {}
}

fn temp_root(label: &str) -> PathBuf {
    let root = env::temp_dir().join(format!("houyi-undo-{label}-{}", id()));
    remove_dir_all(&root).ok();
    create_dir_all(&root).expect("temp root");
    root
}

#[test]
fn test_undo_empty_reports_empty() {
    let root = temp_root("empty");
    let store = Arc::new(SnapshotStore::new(&root).expect("store"));
    let history = SnapshotUndo::new(Arc::new(Mutex::new(UndoStack::new())), store);
    assert!(matches!(history.undo_last(), UndoOutcome::Empty));
    assert_eq!(history.depth(), 0);
    remove_dir_all(&root).ok();
}

#[test]
fn test_undo_restores_file() {
    let root = temp_root("restore");
    let file = root.join("a.txt");
    write(&file, "after").expect("write");
    let store = Arc::new(SnapshotStore::new(&root).expect("store"));
    let stack = Arc::new(Mutex::new(UndoStack::new()));
    stack.lock().expect("stack").push(UndoEntry::BeforeImage {
        path: file.clone(),
        before: Some(b"before".to_vec()),
    });
    let history = SnapshotUndo::new(Arc::clone(&stack), store);
    assert_eq!(history.depth(), 1);
    match history.undo_last() {
        UndoOutcome::Restored(description) => {
            assert!(description.contains("before-image"), "{description}");
        }
        other => panic!("expected a restored outcome, got {other:?}"),
    }
    assert_eq!(fs::read_to_string(&file).expect("read"), "before");
    assert_eq!(history.depth(), 0);
    remove_dir_all(&root).ok();
}

#[test]
fn test_undo_failure_keeps_entry() {
    let root = temp_root("failure");
    let store = Arc::new(SnapshotStore::new(&root).expect("store"));
    let stack = Arc::new(Mutex::new(UndoStack::new()));
    stack.lock().expect("stack").push(UndoEntry::BeforeImage {
        path: root.join("missing").join("a.txt"),
        before: Some(b"before".to_vec()),
    });
    let history = SnapshotUndo::new(Arc::clone(&stack), store);
    match history.undo_last() {
        UndoOutcome::Failed(_) => {}
        other => panic!("expected a failed outcome, got {other:?}"),
    }
    assert_eq!(history.depth(), 1);
    remove_dir_all(&root).ok();
}

#[tokio::test]
async fn test_prune_delegates_to_store() {
    let root = temp_root("prune");
    let audit = Arc::new(RecordingAudit {
        pruned: AtomicUsize::new(0),
        wake: Notify::new(),
    });
    let sink: Arc<dyn SnapshotAuditSink> = audit.clone();
    let store = Arc::new(SnapshotStore::new(&root).expect("store").with_audit(sink));
    let history = SnapshotUndo::new(Arc::new(Mutex::new(UndoStack::new())), Arc::clone(&store));

    history.prune(60, 1024);
    assert_eq!(audit.pruned.load(Ordering::SeqCst), 1);
    audit.wake.notified().await;

    assert!(store.try_acquire_prune());
    history.spawn_prune(60, 1024);
    yield_now().await;
    assert_eq!(audit.pruned.load(Ordering::SeqCst), 1);
    store.finish_prune();

    history.spawn_prune(60, 1024);
    timeout(Duration::from_secs(2), audit.wake.notified())
        .await
        .expect("spawned prune completes");
    assert_eq!(audit.pruned.load(Ordering::SeqCst), 2);
    remove_dir_all(&root).ok();
}
