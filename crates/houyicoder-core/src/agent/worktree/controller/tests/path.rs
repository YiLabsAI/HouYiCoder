//! What a path-driven removal does with a worktree still listed by Git, and
//! with a de-registered shell left in a managed slot.

use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use houyicoder_api::hook_fire::HookFire;
use houyicoder_context::HookEventKind;

use super::super::ExitAction;
use super::child::RecordingHookFire;
use super::make_repo;
use super::test_controller;

/// A path naming a managed worktree removes it through the creation record,
/// even though this session was never inside it.
#[tokio::test]
async fn test_path_removes_registered_tree() {
    let repo = make_repo("path-registered");
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let r = controller
        .enter(Some("feat-p".into()))
        .await
        .expect("enter");
    let tree = PathBuf::from(&r.worktree_path);
    // Leave the session without touching the tree, so it stays registered and
    // a later path removal has no live session competing with it.
    controller
        .exit(ExitAction::Keep, false)
        .await
        .expect("exit keep");
    assert!(tree.exists(), "the kept tree is on disk");
    controller
        .remove_at_path(&tree, false)
        .await
        .expect("path remove of a clean registered tree");
    assert!(!tree.exists(), "the tree is gone");
    remove_dir_all(&repo).ok();
}

/// Without discard, a registered tree that holds an uncommitted file refuses and
/// the directory survives the refusal; with discard it is removed.
#[tokio::test]
async fn test_path_refuses_dirty_tree() {
    let repo = make_repo("path-dirty");
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let r = controller
        .enter(Some("feat-q".into()))
        .await
        .expect("enter");
    let tree = PathBuf::from(&r.worktree_path);
    write(tree.join("draft.txt"), b"uncommitted").expect("draft");
    controller
        .exit(ExitAction::Keep, false)
        .await
        .expect("exit keep");
    controller
        .remove_at_path(&tree, false)
        .await
        .expect_err("a tree with an uncommitted file refuses without discard");
    assert!(tree.exists(), "the tree survives the refusal");
    // With discard the removal proceeds.
    controller
        .remove_at_path(&tree, true)
        .await
        .expect("path remove with discard");
    assert!(!tree.exists(), "the tree is gone after discard");
    remove_dir_all(&repo).ok();
}

/// A path that no longer resolves is a de-registered shell, and the sweep
/// reaches it even though this session is not inside it.
#[tokio::test]
async fn test_path_sweeps_leftover() {
    let repo = make_repo("path-leftover");
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let leftover = repo.join(".houyicoder").join("worktrees").join("slot-1");
    create_dir_all(leftover.join(".claude")).expect("leftover dirs");
    write(
        leftover.join(".claude").join("settings.json"),
        b"{\"model\":\"x\"}",
    )
    .expect("control-plane settings");
    controller
        .remove_at_path(&leftover, false)
        .await
        .expect("sweep a settings-only leftover");
    assert!(!leftover.exists(), "the leftover is gone");
    remove_dir_all(&repo).ok();
}

/// The removal fires one worktree-remove hook event named for the path, so a
/// path removal is observable the same way a slug removal is.
#[tokio::test]
async fn test_path_removal_fires_event() {
    let repo = make_repo("path-event");
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let shell = repo.join(".houyicoder").join("worktrees").join("shell-2");
    create_dir_all(&shell).expect("shell dir");
    let seen = Arc::new(Mutex::new(Vec::new()));
    controller.set_hook_fire(Some(Arc::new(RecordingHookFire {
        events: Arc::clone(&seen),
    }) as Arc<dyn HookFire>));
    controller
        .remove_at_path(&shell, false)
        .await
        .expect("sweep empty shell");
    let kinds: Vec<HookEventKind> = seen.lock().unwrap().clone();
    assert!(
        kinds.contains(&HookEventKind::WorktreeRemove),
        "the removal fires the remove event: {kinds:?}"
    );
    remove_dir_all(&repo).ok();
}
