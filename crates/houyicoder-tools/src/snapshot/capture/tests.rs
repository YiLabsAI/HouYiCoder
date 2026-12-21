//! Tests for snapshot tree copies and restores across snapshot stores.

use std::env::temp_dir;
use std::fs::create_dir_all;
use std::fs::read_to_string;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::Path;
use std::path::PathBuf;
use std::process::id;
use std::slice::from_ref;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use walkdir::WalkDir;

use super::super::EXTRA_ROOTS_DIR;
use super::super::SnapshotStore;
use super::super::UndoEntry;
use super::namespace_lock_path;

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TestRoot {
    path: PathBuf,
}

impl TestRoot {
    fn new(label: &str) -> Self {
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = temp_dir().join(format!("hy-snap-{label}-{}-{seq}", id()));
        drop(remove_dir_all(&path));
        create_dir_all(&path).expect("create root");
        Self { path }
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        drop(remove_dir_all(&self.path));
    }
}

fn mark_store(dir: &Path) {
    create_dir_all(dir).expect("create store");
    write(namespace_lock_path(dir), "").expect("write store marker");
}

fn store_snapshot(store: &SnapshotStore, extra: &[PathBuf]) -> UndoEntry {
    store.snapshot(extra).expect("snapshot")
}

fn snapshot_store_path(entry: &UndoEntry) -> &Path {
    let UndoEntry::CoWSnapshot { store_path, .. } = entry else {
        panic!("expected a CoW snapshot");
    };
    store_path
}

fn has_store_marker(root: &Path) -> bool {
    let marker = namespace_lock_path(root);
    let name = marker.file_name();
    WalkDir::new(root)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .any(|entry| Some(entry.file_name()) == name)
}

/// An additional root that contains another store must not copy that store's
/// tree, so a store nested under a shared parent cannot be cloned.
#[test]
fn test_snapshot_skips_nested_store() {
    let root = TestRoot::new("nested");
    let workspace = root.path.join("workspace");
    let store_root = root.path.join("store");
    create_dir_all(&workspace).expect("workspace");
    write(workspace.join("real.txt"), "real").expect("write real");
    let parent = root.path.join("shared");
    create_dir_all(&parent).expect("parent");
    write(parent.join("keep.txt"), "keep").expect("write keep");
    let foreign = parent.join("other-store");
    mark_store(&foreign);
    write(foreign.join("snap-1.txt"), "foreign").expect("write foreign");
    let store = SnapshotStore::new_at(&workspace, &store_root).expect("store");
    let entry = store_snapshot(&store, &[parent]);
    let store_path = snapshot_store_path(&entry);
    let extra = store_path.join(EXTRA_ROOTS_DIR).join("0");
    assert!(extra.join("keep.txt").is_file(), "sibling content copied");
    assert!(
        !extra.join("other-store").exists(),
        "the nested snapshot store is excluded"
    );
}

/// Restoring a snapshot with additional roots writes each extra tree back to
/// its original root and returns the workspace files as captured.
#[test]
fn test_snapshot_restores_extra_root() {
    let root = TestRoot::new("extra");
    let workspace = root.path.join("workspace");
    let store_root = root.path.join("store");
    let extra = root.path.join("extra");
    create_dir_all(&workspace).expect("workspace");
    create_dir_all(&extra).expect("extra");
    write(workspace.join("real.txt"), "real").expect("write real");
    write(extra.join("note.txt"), "before").expect("write extra");
    let store = SnapshotStore::new_at(&workspace, &store_root).expect("store");
    let entry = store_snapshot(&store, from_ref(&extra));
    write(extra.join("note.txt"), "after").expect("overwrite extra");
    store.restore(&entry).expect("restore");
    assert_eq!(
        read_to_string(extra.join("note.txt")).expect("read extra"),
        "before"
    );
}

/// A before-image restore writes saved bytes back, removes a file that did
/// not exist before, and accepts a missing path for an absent before-image.
#[test]
fn test_restore_before_image() {
    let root = TestRoot::new("before-image");
    let workspace = root.path.join("workspace");
    create_dir_all(&workspace).expect("workspace");
    let store = SnapshotStore::new_at(&workspace, root.path.join("store")).expect("store");
    let existing = workspace.join("edited.txt");
    let created = workspace.join("created.txt");
    let missing = workspace.join("missing.txt");
    write(&existing, "now").expect("write existing");
    write(&created, "now").expect("write created");
    store
        .restore(&UndoEntry::BeforeImage {
            path: existing.clone(),
            before: Some(b"was".to_vec()),
        })
        .expect("restore bytes");
    assert_eq!(read_to_string(&existing).expect("read"), "was");
    store
        .restore(&UndoEntry::BeforeImage {
            path: created.clone(),
            before: None,
        })
        .expect("remove created");
    assert!(!created.exists(), "a created file is removed");
    store
        .restore(&UndoEntry::BeforeImage {
            path: missing,
            before: None,
        })
        .expect("missing path is accepted");
}

/// Generated trees at the walked root's top level are excluded from the
/// snapshot and from the workspace size, while ordinary files count.
#[test]
fn test_snapshot_prunes_generated_trees() {
    let root = TestRoot::new("prune");
    let workspace = root.path.join("workspace");
    let store_root = root.path.join("store");
    for dir in ["target", "target-debug", "node_modules", ".git", ".claude"] {
        let tree = workspace.join(dir);
        create_dir_all(&tree).expect("generated dir");
        write(tree.join("file.txt"), "0123456789").expect("write generated");
    }
    create_dir_all(&workspace).expect("workspace");
    write(workspace.join("real.txt"), "real").expect("write real");
    let store = SnapshotStore::new_at(&workspace, &store_root).expect("store");
    assert_eq!(store.workspace_size(), 4, "only the real file is counted");
    let entry = store_snapshot(&store, &[]);
    let store_path = snapshot_store_path(&entry);
    for dir in ["target", "target-debug", "node_modules", ".git", ".claude"] {
        assert!(
            !store_path.join(dir).exists(),
            "generated dir {dir} is excluded"
        );
    }
    assert!(
        store_path.join("real.txt").is_file(),
        "the real file copies"
    );
}

/// A snapshot store nested anywhere in the workspace tree is excluded from
/// the workspace copy, so the workspace snapshot never clones another store.
#[test]
fn test_snapshot_workspace_skips_store() {
    let root = TestRoot::new("workspace");
    let workspace = root.path.join("workspace");
    let store_root = root.path.join("store");
    create_dir_all(&workspace).expect("workspace");
    write(workspace.join("real.txt"), "real").expect("write real");
    let foreign = workspace.join("nested/foreign-store");
    mark_store(&foreign);
    write(foreign.join("snap-1.txt"), "foreign").expect("write foreign");
    let store = SnapshotStore::new_at(&workspace, &store_root).expect("store");
    let entry = store_snapshot(&store, &[]);
    let store_path = snapshot_store_path(&entry);
    assert!(store_path.join("real.txt").is_file(), "workspace copied");
    assert!(
        !store_path.join("nested/foreign-store").exists(),
        "the nested store is not cloned into the snapshot"
    );
}

/// An additional root that is itself a snapshot store skips the whole root
/// instead of creating an extra sub-tree for it.
#[test]
fn test_snapshot_skips_store_root() {
    let root = TestRoot::new("root");
    let workspace = root.path.join("workspace");
    let store_root = root.path.join("store");
    create_dir_all(&workspace).expect("workspace");
    write(workspace.join("real.txt"), "real").expect("write real");
    let foreign = root.path.join("foreign-store");
    mark_store(&foreign);
    write(foreign.join("snap-1.txt"), "foreign").expect("write foreign");
    let store = SnapshotStore::new_at(&workspace, &store_root).expect("store");
    let entry = store_snapshot(&store, &[foreign]);
    let store_path = snapshot_store_path(&entry);
    assert!(
        !store_path.join(EXTRA_ROOTS_DIR).exists(),
        "a store root creates no extra tree"
    );
}

/// A directory named like a snapshot without the lock marker is ordinary
/// content and copies normally.
#[test]
fn test_snapshot_copies_plain_directory() {
    let root = TestRoot::new("plain");
    let workspace = root.path.join("workspace");
    let store_root = root.path.join("store");
    create_dir_all(workspace.join("snap-5")).expect("snap-5 dir");
    write(workspace.join("snap-5/file.txt"), "content").expect("write file");
    let store = SnapshotStore::new_at(&workspace, &store_root).expect("store");
    let entry = store_snapshot(&store, &[]);
    let store_path = snapshot_store_path(&entry);
    assert!(
        store_path.join("snap-5/file.txt").is_file(),
        "the plain directory is copied"
    );
}

/// The config directory as an additional root copies its settings, sessions,
/// and memory while excluding its nested snapshot store.
#[test]
fn test_snapshot_extra_copies_config() {
    let root = TestRoot::new("config");
    let workspace = root.path.join("workspace");
    let config = workspace.join(".houyicoder");
    create_dir_all(config.join("sessions")).expect("sessions");
    create_dir_all(config.join("memory")).expect("memory");
    write(config.join("settings.json"), "{}").expect("settings");
    write(config.join("sessions/s1.json"), "{}").expect("session file");
    write(config.join("memory/m.md"), "m").expect("memory file");
    let store = SnapshotStore::new(&workspace).expect("store");
    let entry = store_snapshot(&store, &[config]);
    let store_path = snapshot_store_path(&entry);
    let extra = store_path.join(EXTRA_ROOTS_DIR).join("0");
    assert!(extra.join("settings.json").is_file(), "settings copied");
    assert!(extra.join("sessions/s1.json").is_file(), "sessions copied");
    assert!(extra.join("memory/m.md").is_file(), "memory copied");
    assert!(!extra.join("snapshots").exists(), "store excluded");
}

/// Restoring a snapshot that skipped a foreign store leaves the target tree
/// with no store marker introduced by the restore.
#[test]
fn test_restore_leaves_no_store() {
    let root = TestRoot::new("restore");
    let workspace = root.path.join("workspace");
    let store_root = root.path.join("store");
    create_dir_all(&workspace).expect("workspace");
    write(workspace.join("real.txt"), "real").expect("write real");
    let foreign = workspace.join("foreign-store");
    mark_store(&foreign);
    write(foreign.join("snap-1.txt"), "foreign").expect("write foreign");
    let store = SnapshotStore::new_at(&workspace, &store_root).expect("store");
    let entry = store_snapshot(&store, &[]);
    let store_path = snapshot_store_path(&entry);
    assert!(
        !store_path.join("foreign-store").exists(),
        "the foreign store stays out of the snapshot"
    );
    drop(remove_dir_all(&foreign));
    write(workspace.join("real.txt"), "changed").expect("overwrite");
    store.restore(&entry).expect("restore");
    assert_eq!(
        read_to_string(workspace.join("real.txt")).expect("read restored"),
        "real"
    );
    assert!(
        !has_store_marker(&workspace),
        "restore introduces no snapshot store marker"
    );
}
