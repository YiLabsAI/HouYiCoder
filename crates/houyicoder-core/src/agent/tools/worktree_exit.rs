//! The ExitWorktree tool: leaves a worktree session created by enter_worktree.
//! keep preserves the worktree + branch on disk; remove deletes both. A
//! remove with uncommitted changes refuses unless discard_changes=true
//! (fail-closed — the controller lists the work so the user confirms). A
//! remove also takes a name or a path for a tree no session is inside, which
//! is the only route that reaches a shell left under a protected path. Like
//! enter, declared non-concurrency-safe so the loop serializes the fence +
//! cwd switch.

use std::path::Path;
use std::sync::Arc;

use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_protocol::extension::ToolError;
use serde_json::{Value, json};

use crate::agent::worktree_controller::{ExitAction, WorktreeController};

pub struct ExitWorktreeTool {
    controller: Arc<WorktreeController>,
}

impl ExitWorktreeTool {
    pub fn new(controller: Arc<WorktreeController>) -> Self {
        Self { controller }
    }
}

const DESCRIPTION: &str = "\
Exit a worktree session created by enter_worktree and return the session to \
the original working directory. Only operates on worktrees this session \
created with enter_worktree — a no-op when no worktree session is active. \
action=keep leaves the worktree and branch on disk (come back with cd); \
action=remove deletes both. remove with uncommitted files or commits not on \
the original branch refuses unless discard_changes=true — confirm with the \
user before re-invoking with true. Pass name for a managed worktree slug or \
path for any worktree, or a de-registered shell left under .claude/worktrees \
or .houyicoder/worktrees, to remove it through the host when no session is \
inside it.";

impl Tool for ExitWorktreeTool {
    fn name(&self) -> &str {
        "exit_worktree"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["keep", "remove"],
                    "description": "keep leaves the worktree and branch intact on disk; remove deletes both."
                },
                "discard_changes": {
                    "type": "boolean",
                    "description": "Only meaningful with action=remove. When true, discard uncommitted files and commits not on the original branch. When false (default), a remove with such work refuses and lists it."
                },
                "name": {
                    "type": "string",
                    "description": "Optional slug of a managed worktree under .houyicoder/worktrees/ to remove via the host when not currently inside it."
                },
                "path": {
                    "type": "string",
                    "description": "Optional absolute path of a worktree, or of a de-registered worktree shell left in a slot under .houyicoder/worktrees/ or .claude/worktrees/, to remove through the host without a session inside it. Only applies to action=remove."
                }
            },
            "required": ["action"]
        })
    }
    fn execute(&self, _ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        let controller = Arc::clone(&self.controller);
        Box::pin(async move {
            let action = input
                .get("action")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    ToolError::InvalidInput("exit_worktree: action (keep|remove) required".into())
                })?;
            let action = match action {
                "keep" => ExitAction::Keep,
                "remove" => ExitAction::Remove,
                other => {
                    return Err(ToolError::InvalidInput(format!(
                        "exit_worktree: action must be keep or remove, got {other}"
                    )));
                }
            };
            let discard = input
                .get("discard_changes")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // A path names a tree or a shell the session is not in, so it takes
            // the removal path directly. This is the only route that reaches a
            // shell a sandboxed delete left under a protected path, because the
            // fence refuses any command that would remove it.
            if let Some(path) = input
                .get("path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                if !matches!(action, ExitAction::Remove) {
                    return Err(ToolError::InvalidInput(
                        "exit_worktree: path only applies to action=remove".into(),
                    ));
                }
                let removed = controller
                    .remove_at_path(Path::new(path), discard)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                return Ok(json!({
                    "action": "remove",
                    "worktree_path": removed,
                    "message": format!("removed the worktree at {path}"),
                }));
            }
            // A slug names a tree the session is not in, so it takes the
            // removal path directly. A shell removal cannot do this: the fence
            // refuses any tree carrying a protected path, which leaves the
            // registration gone and half a directory behind.
            if let Some(slug) = input
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                if !matches!(action, ExitAction::Remove) {
                    return Err(ToolError::InvalidInput(
                        "exit_worktree: name only applies to action=remove".into(),
                    ));
                }
                let path = controller
                    .remove_managed(slug, discard)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                return Ok(json!({
                    "action": "remove",
                    "worktree_path": path,
                    "message": format!("removed the managed worktree {slug}"),
                }));
            }
            let outcome = controller
                .exit(action, discard)
                .await
                .map_err(|e| ToolError::Failed(e.to_string()))?;
            Ok(json!({
                "action": match outcome.action { ExitAction::Keep => "keep", ExitAction::Remove => "remove" },
                "original_cwd": outcome.original_cwd,
                "worktree_path": outcome.worktree_path,
                "worktree_branch": outcome.worktree_branch,
                "message": outcome.message,
            }))
        })
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn is_read_only(&self) -> bool {
        false
    }
    /// Destructive only on remove — the gate asks the user for a remove.
    fn is_destructive(&self) -> bool {
        false
    }
    fn requires_approval(&self) -> bool {
        false
    }
    fn requires_approval_for(&self, input: &Value) -> bool {
        let removing = input
            .get("action")
            .and_then(|v| v.as_str())
            .is_some_and(|a| a == "remove");
        if !removing {
            return false;
        }
        // A remove that keeps its changes is a plain directory cleanup the user
        // already chose; only a remove that explicitly discards unmerged work
        // asks, since that is the one act that loses what was not committed.
        let discards = input.get("discard_changes").and_then(|v| v.as_bool()) == Some(true);
        if !discards {
            return false;
        }
        // A remove with no tree behind it removes nothing, so asking the user
        // to confirm it asks them to approve an act that cannot happen. A
        // resumed session holds no record of entering a tree, and the card
        // that used to appear for it failed the moment it was accepted.
        let names_tree = input
            .get("name")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
            || input
                .get("path")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
        names_tree || self.controller.current()
    }
}

#[cfg(test)]
mod tests;
