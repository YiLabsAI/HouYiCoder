//! Agent pane actions: acting on the row the cursor points at.
//!
//! Pressing Enter on any row opens its L1 detail inside the pane; pressing t
//! (or Enter inside a child's L1 detail) opens the full teammate transcript
//! view.

use crate::agent_message::ClientCommand;
use crate::state::App;
use crate::view::agents_pane::rows::{AgentRow, pane_rows};

/// What the highlighted row opens. Resolved before any mutation so the row
/// borrow ends with the read.
enum RowTarget {
    /// A child session, and whether its transcript still has to be fetched.
    Child {
        subagent_type: String,
        child_sid: String,
        needs_fetch: bool,
    },
    /// A delegatable type's detail.
    Type { subagent_type: String },
}

/// The running child the action keys act on. foreground says whether the
/// caller still waits on it inline, so a hand-over is still the help it
/// offers; a detached child has none left to give.
struct RunningTarget {
    child_sid: String,
    foreground: bool,
}

impl App {
    fn selected_agent_target(&self) -> Option<RowTarget> {
        let rows = pane_rows(self);
        let selected = self
            .ui
            .panes
            .agents_pane
            .cursor()
            .min(rows.len().saturating_sub(1));
        match rows.get(selected) {
            Some(AgentRow::Running(entry)) => Some(RowTarget::Child {
                subagent_type: entry.subagent_type.clone(),
                child_sid: entry.agent_id.clone(),
                needs_fetch: true,
            }),
            Some(AgentRow::Completed(row)) => Some(RowTarget::Child {
                subagent_type: row.subagent_type.clone(),
                child_sid: row.child_sid.clone(),
                needs_fetch: !row.loaded,
            }),
            Some(AgentRow::Available(entry)) => Some(RowTarget::Type {
                subagent_type: entry.subagent_type.clone(),
            }),
            None => None,
        }
    }

    /// Open the L1 in-pane detail for the row the /agents pane cursor points at.
    pub(crate) fn open_agent_row(&mut self) {
        match self.selected_agent_target() {
            Some(RowTarget::Child {
                subagent_type,
                child_sid,
                ..
            }) => {
                self.ui
                    .panes
                    .agents_pane
                    .open_child_detail(subagent_type, child_sid);
            }
            Some(RowTarget::Type { subagent_type }) => {
                self.ui.panes.agents_pane.open_detail(subagent_type);
            }
            None => {}
        }
    }

    /// Enter the full teammate transcript view for the open child detail or
    /// the highlighted child row on the list.
    pub(crate) fn open_agent_transcript(&mut self) {
        if let Some(child_sid) = self
            .ui
            .panes
            .agents_pane
            .detail()
            .and_then(|d| d.child_sid())
            .map(str::to_string)
        {
            let loaded = self
                .sessions
                .current
                .agents
                .rows
                .iter()
                .find(|r| r.child_sid == child_sid)
                .is_some_and(|r| r.loaded);
            self.ui.panes.agents_pane.close_detail();
            self.enter_teammate_view_for_sid(&child_sid, !loaded);
            return;
        }
        if let Some(RowTarget::Child {
            child_sid,
            needs_fetch,
            ..
        }) = self.selected_agent_target()
        {
            self.enter_teammate_view_for_sid(&child_sid, needs_fetch);
        }
    }

    /// The running child the pane cursor points at, with its row data: only a
    /// running child has anything for the action keys to act on. A type row
    /// and a returned delegation are not live processes. The cursor clamps
    /// the same way the draw and Enter clamp it, so the key acts on the row
    /// the user sees after a shrinking list.
    fn selected_running_agent(&self) -> Option<RunningTarget> {
        let rows = pane_rows(self);
        let selected = self
            .ui
            .panes
            .agents_pane
            .cursor()
            .min(rows.len().saturating_sub(1));
        match rows.get(selected) {
            Some(AgentRow::Running(entry)) => Some(RunningTarget {
                child_sid: entry.agent_id.clone(),
                foreground: entry.foreground,
            }),
            _ => None,
        }
    }

    /// Hand the selected running child to the background. A child already
    /// detached has no inline waiter to release, so the key is a no-op with a
    /// line saying why rather than a command the host would ignore.
    pub(crate) fn background_agent_row(&mut self) {
        let Some(target) = self.selected_running_agent() else {
            self.system_line("agents: no running child selected");
            return;
        };
        if !target.foreground {
            self.system_line("agents: already in the background");
            return;
        }
        if let Err(e) = self.enqueue(ClientCommand::BackgroundChild {
            child_sid: target.child_sid.clone(),
        }) {
            self.system_line(App::enqueue_failure_line("background", e));
            return;
        }
        // The host confirms through the next status frame; flipping the row
        // here just keeps the hint from offering a key already pressed while
        // the child finishes its current turn. A frame that reports the child
        // still inline puts the answer back.
        if let Some(entry) = self
            .sessions
            .current
            .capabilities
            .fleet
            .entries
            .iter_mut()
            .find(|e| e.agent_id == target.child_sid)
        {
            entry.foreground = false;
        }
    }

    /// Stop the selected running child's current turn, the same way the strip
    /// does for its highlighted row.
    pub(crate) fn kill_agent_row(&mut self) {
        let Some(target) = self.selected_running_agent() else {
            self.system_line("agents: no running child selected");
            return;
        };
        if let Err(e) = self.enqueue(ClientCommand::KillChild {
            child_sid: target.child_sid,
        }) {
            self.system_line(App::enqueue_failure_line("stop", e));
        }
    }
}
