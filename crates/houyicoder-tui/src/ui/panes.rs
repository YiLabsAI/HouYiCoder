//! The view states of the on-demand panes, held under one owner so a session
//! switch resets every pane cursor, tab, search query, and drill-down
//! together.

use crate::agents_state::AgentsPaneState;
use crate::fleet::strip_state::FleetStripState;
use crate::hooks_state::HooksPaneState;
use crate::lsp_pane_state::LspPaneState;
use crate::mcp_pane_state::McpPaneState;
use crate::memory_state::MemoryPaneState;
use crate::permission_pane_state::PermissionPaneState;
use crate::skills_state::SkillsPaneState;
use crate::state::TrajectoryPaneState;
use crate::state::model_draft::ModelDraft;
use crate::tasks_state::TasksPaneState;
use crate::ui::sandbox::SandboxPaneState;
use crate::ui::worktree::WorktreePaneState;

/// Where the user is looking inside each pane. The session owns the rows and
/// records these views index, while the selection, open detail, and draft
/// resolve against that content and reset with the session.
#[derive(Default)]
pub(crate) struct PaneStates {
    /// The permission pane state: the selected tab, the cursor row, the
    /// typed-input sub-mode, and the pane-local search buffer.
    pub(crate) permission_pane: PermissionPaneState,
    /// The /skills pane view state: the list cursor and the open detail
    /// (body request, body text, scroll position).
    pub(crate) skills_pane: SkillsPaneState,
    /// The /tasks pane view state: the list cursor, the open detail, and the
    /// read schedule that keeps a running task's output current.
    pub(crate) tasks_pane: TasksPaneState,
    /// The hooks pane state: the drill-down level (0 = event list, 1 = the
    /// selected event detail) and the selected event index.
    pub(crate) hooks_pane: HooksPaneState,
    /// The /mcp pane interaction state: the list cursor and the open detail
    /// level. The status rows the host returned are the session capability.
    pub(crate) mcp_pane: McpPaneState,
    /// The /lsp pane interaction state: the list cursor, the open detail
    /// level, the status rows the host returned, and the reply its actions
    /// wait on.
    pub(crate) lsp_pane: LspPaneState,
    /// The /memory pane interaction state: the scope tab, the list cursor
    /// and search query, and the detail drill-down.
    pub(crate) memory: MemoryPaneState,
    /// The /agents pane interaction state: one list cursor across the
    /// running, completed, and available sections, plus the open type detail.
    pub(crate) agents_pane: AgentsPaneState,
    /// The footer fleet strip interaction state: the highlighted child row
    /// and the elapsed counters' repaint pacing.
    pub(crate) fleet: FleetStripState,
    /// The /model pane draft: the row the focus sits on, the level and tier
    /// the user adjusted, the setting the arrows take, and the dirty flag a
    /// committed snapshot respects.
    pub(crate) model: ModelDraft,
    /// The /trajectory pane drill level, cursor, and selection. One owner
    /// for the pane position, so the selection and cursor move together.
    pub(crate) trajectory: TrajectoryPaneState,
    /// The /worktrees pane list cursor, search query, and drill-down level.
    pub(crate) worktree_pane: WorktreePaneState,
    /// The /sandbox pane open tab, the checkpoints listing position, and the
    /// answers the host gave about the boundaries and the recorded writes.
    pub(crate) sandbox_pane: SandboxPaneState,
}

impl PaneStates {
    /// Reset every pane view state so a session switch starts as if fresh.
    pub(crate) fn reset_for_session_switch(&mut self) {
        *self = Self::default();
    }
}
