//! Engine-owned tools that read or change session and agent state.
//!
//! Submodules are private; the public surface is the named re-exports
//! below. Internal callers within the tools tree reach siblings via
//! crate::agent::, and cross-crate consumers go through the agent facade.

use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_protocol::extension::ToolError;

mod conversation_search;
mod delegation;
mod memory_archive;
mod memory_delete;
mod memory_promote_demote;
mod memory_read;
mod memory_search;
mod memory_write;
mod skill;
mod task_tools;
mod worktree_enter;
mod worktree_exit;

pub use conversation_search::ConversationSearchTool;
pub use delegation::DelegationTool;
pub use memory_archive::MemoryArchiveTool;
pub use memory_delete::MemoryDeleteTool;
pub use memory_promote_demote::{MemoryDemoteTool, MemoryPromoteTool};
pub use memory_read::MemoryReadTool;
pub use memory_search::MemorySearchTool;
pub use memory_write::MemoryWriteTool;
pub use skill::SkillTool;
pub use task_tools::{SendMessageTool, TaskListTool, TaskOutputTool, TaskStopTool};
pub use worktree_enter::EnterWorktreeTool;
pub use worktree_exit::ExitWorktreeTool;
