//! The exit tool's approval gate and the by-name managed removal.

use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::fs::write;
use std::path::PathBuf;
use std::process::Command;

use houyicoder_api::tool::Tool;
use houyicoder_api::tool::ToolCtx;
use houyicoder_context::SessionId;
use serde_json::json;

use super::ExitWorktreeTool;
use crate::agent::tools::worktree_enter::EnterWorktreeTool;
use crate::agent::worktree::controller::tests::test_controller;
use crate::agent::worktree::test_support::make_repo;
use crate::agent::worktree_controller::ExitAction;

/// A remove with no tree behind it removes nothing, so asking the user to
/// confirm it asks them to approve an act that cannot happen. A resumed
/// session holds no record of entering a tree, and the card that used to
/// appear for it failed the moment it was accepted.
#[test]
fn test_remove_untracked_asks_nothing() {
    let repo = make_repo(91);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let tool = ExitWorktreeTool::new(controller);
    assert!(
        !tool.requires_approval_for(&json!({"action": "remove"})),
        "no active session and no name means no removable tree"
    );
    drop(remove_dir_all(&repo));
}

/// Keep never asks: it leaves everything on disk, and the exit card is for a
/// removal the user has to accept.
#[test]
fn test_keep_needs_no_approval() {
    let repo = make_repo(92);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let tool = ExitWorktreeTool::new(controller);
    assert!(!tool.requires_approval_for(&json!({"action": "keep"})));
    drop(remove_dir_all(&repo));
}

/// A removal that names a tree and discards its work is a real removal, so the
/// user is asked. A removal that keeps the work runs without a card. The name
/// is what tells the gate there is something to take apart when the session
/// itself is not inside one.
#[test]
fn test_named_remove_needs_approval() {
    let repo = make_repo(93);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let tool = ExitWorktreeTool::new(controller);
    assert!(tool.requires_approval_for(&json!({
        "action": "remove",
        "name": "s36-ux-fix",
        "discard_changes": true
    })));
    assert!(!tool.requires_approval_for(&json!({
        "action": "remove",
        "name": "s36-ux-fix"
    })));
    drop(remove_dir_all(&repo));
}

/// A managed tree the session is not inside is taken apart by the host: the
/// directory and its branch both go, so a caller never has to reach for a
/// shell removal. A shell removal cannot finish this job, because the fence
/// refuses any tree carrying a protected path and leaves the registration gone
/// with half a directory on disk behind it.
#[tokio::test]
async fn test_named_remove_clears_tree() {
    let repo = make_repo(94);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    // A tree this product created, so the managed path owns its record.
    let created = controller
        .enter(Some("left-behind".into()))
        .await
        .expect("enter");
    controller
        .exit(ExitAction::Keep, false)
        .await
        .expect("keep");
    let tree = PathBuf::from(&created.worktree_path);
    assert!(tree.is_dir(), "the kept tree is on disk");

    let tool = ExitWorktreeTool::new(controller);
    let out = tool
        .execute(
            ToolCtx::new("call").with_session(SessionId::new()),
            json!({"action": "remove", "name": "left-behind", "discard_changes": true}),
        )
        .await
        .expect("the host removes the named tree");
    assert_eq!(out["action"], "remove");
    assert!(!tree.exists(), "the directory is gone: {}", tree.display());
    #[expect(
        clippy::disallowed_methods,
        reason = "test scaffolding reading a branch list, not an engine spawn"
    )]
    let branches = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["branch", "--list", "worktree-left-behind"])
        .output()
        .expect("list branches");
    assert!(
        String::from_utf8_lossy(&branches.stdout).trim().is_empty(),
        "the branch went with the tree"
    );
    drop(remove_dir_all(&repo));
}

/// A slug says which tree, not what may be destroyed. A named removal without
/// an explicit acceptance of loss must leave uncommitted work where it is:
/// the tool contract says a remove with such work refuses, and a caller that
/// never said "discard" has not agreed to lose it.
#[tokio::test]
async fn test_named_remove_keeps_work() {
    let repo = make_repo(95);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let created = controller
        .enter(Some("with-work".into()))
        .await
        .expect("enter");
    controller
        .exit(ExitAction::Keep, false)
        .await
        .expect("keep");
    let tree = PathBuf::from(&created.worktree_path);
    write(tree.join("draft.txt"), "unsaved thought\n").expect("write a change");

    let tool = ExitWorktreeTool::new(controller);
    let refused = tool
        .execute(
            ToolCtx::new("call").with_session(SessionId::new()),
            json!({"action": "remove", "name": "with-work"}),
        )
        .await;
    assert!(
        refused.is_err(),
        "a dirty tree is not removed without an explicit discard"
    );
    assert!(
        tree.join("draft.txt").exists(),
        "the uncommitted file survives the refusal"
    );
    drop(remove_dir_all(&repo));
}

/// The schema includes the path key so a caller can name a tree it is not
/// inside, which is the de-registered leftover the model cannot otherwise reach.
#[test]
fn test_schema_includes_path() {
    let repo = make_repo(93);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let tool = ExitWorktreeTool::new(controller);
    let schema = tool.input_schema();
    assert_eq!(
        schema["properties"]["path"]["type"], "string",
        "the path key is a string field in the schema"
    );
    drop(remove_dir_all(&repo));
}

/// A path names a de-registered leftover the session is not inside, so the tool
/// sweeps it through the host. This is the one route that reaches a directory a
/// sandboxed delete left behind, because a leftover removal the agent runs
/// itself is stopped by the fence at the protected settings file.
#[tokio::test]
async fn test_path_removes_leftover() {
    let repo = make_repo(96);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let leftover = repo.join(".claude").join("worktrees").join("residue");
    let control = leftover.join(".claude");
    create_dir_all(&control).expect("control dir");
    write(control.join("settings.json"), "{}").expect("settings file");

    let tool = ExitWorktreeTool::new(controller);
    let out = tool
        .execute(
            ToolCtx::new("call").with_session(SessionId::new()),
            json!({"action": "remove", "path": leftover.to_string_lossy()}),
        )
        .await
        .expect("the host sweeps the leftover");
    assert_eq!(out["action"], "remove");
    assert!(!leftover.exists(), "the leftover directory is gone");
    drop(remove_dir_all(&repo));
}

/// A path removal without discard leaves a shell that holds work where it is,
/// and the refusal names the entry that stopped it.
#[tokio::test]
async fn test_path_keeps_work() {
    let repo = make_repo(97);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let shell = repo.join(".houyicoder").join("worktrees").join("residue");
    create_dir_all(&shell).expect("shell");
    write(shell.join("notes.txt"), "work").expect("stray file");

    let tool = ExitWorktreeTool::new(controller);
    let refused = tool
        .execute(
            ToolCtx::new("call").with_session(SessionId::new()),
            json!({"action": "remove", "path": shell.to_string_lossy()}),
        )
        .await;
    assert!(
        refused.is_err(),
        "a shell holding work is not swept without discard"
    );
    assert!(
        shell.join("notes.txt").exists(),
        "its work survives the refusal"
    );
    drop(remove_dir_all(&repo));
}

/// A path only removes; asking it to keep is an error, because keeping leaves
/// the named thing on disk and the act a path names is a removal.
#[tokio::test]
async fn test_path_rejects_keep() {
    let repo = make_repo(98);
    let (controller, _store, _cwd) = test_controller(&repo, 0);
    let tool = ExitWorktreeTool::new(controller);
    let refused = tool
        .execute(
            ToolCtx::new("call").with_session(SessionId::new()),
            json!({"action": "keep", "path": "/tmp/anywhere"}),
        )
        .await;
    assert!(refused.is_err(), "path only applies to action=remove");
    drop(remove_dir_all(&repo));
}

#[tokio::test]
async fn test_enter_adopts_linked_worktree() {
    let repo = make_repo(99);
    let (controller, _store, cwd_handle) = test_controller(&repo, 0);
    let linked = repo.join(".worktrees").join("adopted");
    #[expect(
        clippy::disallowed_methods,
        reason = "test scaffolding creating a linked git worktree"
    )]
    let out = Command::new("git")
        .args(["worktree", "add", "-b", "feat/adopted"])
        .arg(&linked)
        .current_dir(&repo)
        .output()
        .expect("git worktree add");
    assert!(out.status.success(), "{:?}", out);

    let enter_tool = EnterWorktreeTool::new(controller.clone());
    let entered = enter_tool
        .execute(ToolCtx::new("call"), json!({"path": ".worktrees/adopted"}))
        .await
        .expect("enter_worktree adopts linked tree by relative path");
    assert_eq!(entered["worktree_branch"], "feat/adopted");
    assert!(controller.current());
    assert_eq!(
        dunce::canonicalize(&*cwd_handle.read().unwrap()).unwrap(),
        dunce::canonicalize(&linked).unwrap()
    );
    controller
        .exit(ExitAction::Keep, false)
        .await
        .expect("exit keep");
    drop(remove_dir_all(&repo));
}

/// An adoption that names a branch or base the tree does not have is refused
/// before the session moves: the cwd stays where it was and no session is
/// installed. A matching branch and an ancestor base adopt the tree.
#[tokio::test]
async fn test_enter_refuses_wrong_branch() {
    let repo = make_repo(98);
    let (controller, _store, cwd_handle) = test_controller(&repo, 0);
    let before = cwd_handle.read().unwrap().clone();
    let linked = repo.join(".worktrees").join("checked");
    #[expect(
        clippy::disallowed_methods,
        reason = "test scaffolding creating a linked git worktree"
    )]
    let out = Command::new("git")
        .args(["worktree", "add", "-b", "feat/checked"])
        .arg(&linked)
        .current_dir(&repo)
        .output()
        .expect("git worktree add");
    assert!(out.status.success(), "{:?}", out);

    let tool = EnterWorktreeTool::new(controller.clone());
    for (input, reason) in [
        (
            json!({"path": ".worktrees/checked", "branch": "feat/other"}),
            "requested branch",
        ),
        (
            json!({"path": ".worktrees/checked", "base": "no-such-ref"}),
            "does not resolve",
        ),
        (
            json!({"path": ".worktrees/checked", "base": "--output=x"}),
            "is not a ref",
        ),
        (json!({"branch": "feat/checked"}), "only when adopting"),
        (
            json!({"path": ".worktrees/checked", "name": "x"}),
            "not both",
        ),
    ] {
        let err = tool
            .execute(ToolCtx::new("call"), input)
            .await
            .expect_err("a mismatched adoption is refused");
        assert!(err.to_string().contains(reason), "{reason}: {err}");
        assert!(!controller.current(), "no session after a refusal");
        assert_eq!(*cwd_handle.read().unwrap(), before, "cwd unchanged");
    }

    let entered = tool
        .execute(
            ToolCtx::new("call"),
            json!({"path": ".worktrees/checked", "branch": "feat/checked", "base": "HEAD"}),
        )
        .await
        .expect("a matching branch and ancestor base adopt the tree");
    assert_eq!(entered["worktree_branch"], "feat/checked");
    controller
        .exit(ExitAction::Keep, false)
        .await
        .expect("exit keep");
    drop(remove_dir_all(&repo));
}
