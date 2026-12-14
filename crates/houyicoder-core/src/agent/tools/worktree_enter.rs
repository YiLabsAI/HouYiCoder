//! The EnterWorktree tool: a passive capability the model invokes only when
//! the user explicitly asks to work in a worktree. Creates (or resumes) a
//! linked worktree, narrows the sandbox fence + cwd into it. Delegates to the
//! WorktreeController. Declared non-concurrency-safe so the agent loop
//! serializes it (a cwd + fence switch is process-global state; a parallel
//! tool dispatch in the same turn would race it).

use std::path::Path;
use std::sync::Arc;

use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::PFut;
use houyicoder_protocol::extension::ToolError;
use serde_json::{Value, json};

use crate::agent::worktree_controller::{WorktreeController, WorktreeExpectation};

pub struct EnterWorktreeTool {
    controller: Arc<WorktreeController>,
}

impl EnterWorktreeTool {
    pub fn new(controller: Arc<WorktreeController>) -> Self {
        Self { controller }
    }
}

const DESCRIPTION: &str = "\
Create or enter an isolated git worktree and switch the session into it. \
Use this tool when the user explicitly asks to work in a worktree or after \
creating one with git worktree add. Do NOT call it for plain branch work — \
use normal git commands then. Pass path to adopt an existing linked worktree \
at that directory (syncing session cwd and sandbox fence), or omit path to \
create one under the project state dir (optionally named by name). With \
path, branch requires the adopted tree to be checked out on that branch and \
base requires its commit to descend from that ref; a mismatch refuses the \
enter and leaves the session where it was. Use exit_worktree to leave (keep \
or remove).";

impl Tool for EnterWorktreeTool {
    fn name(&self) -> &str {
        "enter_worktree"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Optional name for a new worktree. Each slash-separated segment may contain only letters, digits, dots, underscores, and dashes; max 64 chars."
                },
                "path": {
                    "type": "string",
                    "description": "Optional path to an existing linked git worktree (absolute or relative to repo root) to adopt as the session cwd and sandbox fence."
                },
                "branch": {
                    "type": "string",
                    "description": "With path: the branch the adopted worktree must have checked out."
                },
                "base": {
                    "type": "string",
                    "description": "With path: a branch or commit the adopted worktree's commit must descend from."
                }
            }
        })
    }
    fn execute(&self, _ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        let controller = Arc::clone(&self.controller);
        Box::pin(async move {
            let field = |key: &str| {
                input
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            };
            let path = field("path");
            let expect = WorktreeExpectation {
                branch: field("branch"),
                base: field("base"),
            };
            if path.is_none() && expect != WorktreeExpectation::default() {
                return Err(ToolError::Failed(
                    "enter_worktree: branch and base apply only when adopting an existing worktree by path".into(),
                ));
            }
            if path.is_some() && field("name").is_some() {
                return Err(ToolError::Failed(
                    "enter_worktree: pass either name to create a worktree or path to adopt one, not both".into(),
                ));
            }
            let result = if let Some(target) = path {
                controller
                    .enter_at(Path::new(&target), &expect)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?
            } else {
                let name = input.get("name").and_then(|v| v.as_str()).map(String::from);
                controller
                    .enter(name)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?
            };
            Ok(json!({
                "worktree_path": result.worktree_path,
                "worktree_branch": result.worktree_branch,
                "message": result.message,
            }))
        })
    }
    fn is_concurrency_safe(&self) -> bool {
        false
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn is_destructive(&self) -> bool {
        false
    }
    fn requires_approval(&self) -> bool {
        false
    }
}
