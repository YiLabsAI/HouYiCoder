//! Pure routing predicates the dispatcher asks before touching a turn: which
//! requests may answer while a turn runs, what a missing background task
//! replies, and how a refused direct shell run maps to a category.

use houyicoder_core::agent::DirectShellError;
use houyicoder_protocol::envelope::ResponsePayload;
use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::frontend::{BackgroundTaskId, FrontendRequest};

/// The refusal a task request gets when the host holds no such command.
pub(super) fn unknown_task(id: BackgroundTaskId) -> ResponsePayload {
    ResponsePayload::Error(ProtocolError::new(
        ErrorCategory::InvalidRequest,
        format!("no background task {}", id.label()),
        false,
    ))
}

/// Whether a request can be answered while a turn runs: it only reads
/// state, or it writes state the running turn does not read, so handling it
/// now cannot race the turn.
pub(super) fn skips_turn_wait(payload: &FrontendRequest) -> bool {
    matches!(
        payload,
        FrontendRequest::Status
            | FrontendRequest::SandboxBoundaries
            | FrontendRequest::SandboxCheckpoints
            | FrontendRequest::SandboxTexts { .. }
            | FrontendRequest::Metrics
            | FrontendRequest::Context
            | FrontendRequest::Trajectory
            | FrontendRequest::Agents
            | FrontendRequest::WorktreePreview { .. }
            | FrontendRequest::ToolList
            | FrontendRequest::Hooks
            | FrontendRequest::McpStatusList
            | FrontendRequest::McpReconnect { .. }
            | FrontendRequest::McpSetEnabled { .. }
            | FrontendRequest::LspStatusList
            | FrontendRequest::LspRestart { .. }
            | FrontendRequest::LspSetEnabled { .. }
            | FrontendRequest::Skills
            | FrontendRequest::SkillBody { .. }
            | FrontendRequest::MemoryList
            | FrontendRequest::MemoryShow { .. }
            | FrontendRequest::MemoryToggleState
            | FrontendRequest::ModelInfo
            | FrontendRequest::ChildTranscript { .. }
            // A kill stops a command that runs beside the turn rather than
            // touching the turn, so it is answerable while the turn runs;
            // that is exactly when a user reaches for it.
            | FrontendRequest::ListBackgroundTasks
            | FrontendRequest::BackgroundTaskDetail { .. }
            | FrontendRequest::KillBackgroundTask { .. }
            | FrontendRequest::DetachBackgroundTask { .. }
            | FrontendRequest::RenameSession { .. }
            | FrontendRequest::PermissionMode
            | FrontendRequest::PermissionRules
            | FrontendRequest::PermissionAskBeforeGit { .. }
            // Permission and configuration edits change what the next tool
            // call is allowed to do; they do not touch the turn in flight, and
            // a user reaching for them mid-turn is exactly the moment they are
            // needed. Refusing them here is what made the pane look frozen
            // while a delegated child ran.
            | FrontendRequest::PermissionCycleMode
            | FrontendRequest::PermissionAddRule { .. }
            | FrontendRequest::PermissionRemoveRule { .. }
            | FrontendRequest::PermissionAddWorkingDir { .. }
            | FrontendRequest::PermissionRemoveWorkingDir { .. }
            | FrontendRequest::MemoryToggle { .. }
            | FrontendRequest::MemoryForget { .. }
            | FrontendRequest::MemoryRestore { .. }
            | FrontendRequest::DebugSet { .. }
            | FrontendRequest::RecapConfigSet { .. }
            | FrontendRequest::AutoApproveConfigSet { .. }
    )
}

/// How the host refuses a direct shell run: the category a client reads to
/// decide what to do next, and whether the same request may succeed on a
/// later attempt.
///
/// A paused host and one already driving a run are retryable, because both
/// states change on their own. A missing shell tool is not: the registry does
/// not change while the host runs, so the same request meets the same answer.
/// A command the host cannot accept as sent is a client fault, and a failed
/// transcript write is this host failing.
pub(super) fn direct_shell_refusal(err: &DirectShellError) -> (ErrorCategory, bool) {
    match err {
        DirectShellError::RunnerPaused | DirectShellError::Busy => {
            (ErrorCategory::Unavailable, true)
        }
        DirectShellError::NoShellTool => (ErrorCategory::Unavailable, false),
        DirectShellError::EmptyCommand => (ErrorCategory::InvalidRequest, false),
        DirectShellError::Transcript(_) => (ErrorCategory::Internal, false),
    }
}
