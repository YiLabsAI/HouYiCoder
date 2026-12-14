//! Application state shared by rendering, key routing, and session updates.
//!
//! App is the composition shell; cohesive concerns own their state and
//! transitions in dedicated types rather than adding parallel fields here.

use crate::agent_message::SessionMessage;
#[cfg(test)]
use crate::fold::compute_fold_groups;
use houyicoder_protocol::tool::strip_ansi;
use std::fmt;
use std::time::Duration;
use std::time::Instant;

pub use crate::transcript::store as transcript;
pub(crate) use crate::transcript::{
    cursors, history_state as history_read, parked_view_states, scan_chunk, scan_state, search_read,
};
pub(crate) use crate::ui::enums;
pub(crate) use crate::view::model_pane::draft as model_draft;
pub(crate) use crate::view::trajectory_pane::state as trajectory;

#[cfg(test)]
use crate::composition::app as test_app;
use crate::run_state::{RunProgress, RunState};
use crate::sessions::Sessions;
use crate::ui::Ui;
use crate::workflow::Workflow;
use houyicoder_protocol::envelope::RequestId;

pub use self::enums::{
    CyclicTab, LiveBlock, MemoryScopeTab, Pane, PermissionInput, PermissionTab, Screen, Stage,
    StatusTab, TrustChoice, ViewportMode, pane_for_stage,
};
use crate::agent_message::fleet::PaneAgents;
pub(crate) use crate::state::cursors::EventCursor;
pub(crate) use crate::state::parked_view_states::ParkedViewStates;
pub use crate::state::trajectory::{
    TrajectoryDrill, TrajectoryPaneState, TrajectorySelection, TrajectoryTurnKey,
};
use crate::view::agents_pane::rows::{AgentRow, pane_rows};
use std::fmt::Debug;

/// Live progress for one long-running tool call (bash): elapsed seconds, the
/// call's own timeout when it declared one, and the most recent output lines
/// for the preview under the row. Updated per ToolProgress tick; cleared when
/// the result lands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BashProgress {
    pub elapsed_secs: u64,
    pub timeout_secs: Option<u64>,
    pub tail: Vec<String>,
}

/// Seconds a call runs before its row starts reporting: a shorter one is over
/// before a reader could look, and a row that appears and vanishes is noise.
pub(crate) const PROGRESS_AFTER_SECS: u64 = 2;

/// Output lines the running row previews. Enough to see that a long build is
/// moving, few enough that the preview does not take the transcript over.
pub(crate) const PREVIEW_LINES: usize = 5;

impl BashProgress {
    /// What the running row shows for this tick, or None when it is too young
    /// to report. Two ticks with the same signature render identical rows, so a
    /// caller can skip a redraw when it does not change. One place computes it
    /// so the ticker and the row cannot drift apart on what counts as visible.
    pub(crate) fn visible_signature(&self) -> Option<(u64, Option<u64>, Vec<String>)> {
        if self.elapsed_secs < PROGRESS_AFTER_SECS {
            return None;
        }
        let mut preview: Vec<String> = self
            .tail
            .iter()
            .map(|line| strip_ansi(line))
            .filter(|line| !line.trim().is_empty())
            .collect();
        let first = preview.len().saturating_sub(PREVIEW_LINES);
        preview.drain(..first);
        for line in &mut preview {
            *line = line.trim_end().to_string();
        }
        Some((self.elapsed_secs, self.timeout_secs, preview))
    }
}

#[derive(Default, Debug)]
pub(crate) struct CurrentTurnBoundary {
    pub(crate) line_index: usize,
}

/// Top-level state composed from session wiring and domain-owned UI state.
pub struct App {
    /// The frontend's presentation and interaction state.
    pub ui: Ui,
    /// The spec-plan-review-verify-artifact lifecycle fields, bundled as one
    /// owner toward the final shell.
    pub(crate) workflow: Workflow,
    /// The presented session and the resumable-session catalog, held as one
    /// value so a swap replaces both and a lost connection never drops the
    /// identity.
    pub(crate) sessions: Sessions,
}

impl App {
    /// The working transcript, borrowed for read paths and black-box tests.
    /// The conversation lives on the session; App exposes one read handle so
    /// callers do not reach through the session value.
    pub fn transcript(&self) -> &transcript::Transcript {
        &self.sessions.current.transcript
    }

    /// Poll the live connection's startup handshake. A public seam for an
    /// integration test that must observe the driver's readiness before it
    /// swaps the session; in-crate paths read the session field directly.
    pub fn poll_startup(&mut self, timeout: Duration) -> Option<SessionMessage> {
        self.sessions
            .current
            .connection
            .as_mut()?
            .poll_startup(timeout)
    }

    /// Public read seam for the session-owned returned-delegation rows.
    /// In-crate render and key paths read the session field directly;
    /// external integration tests reach the rows through this handle instead of
    /// the crate-private sessions field.
    pub fn agents(&self) -> &PaneAgents {
        &self.sessions.current.agents
    }

    /// Public mut seam for the session-owned returned-delegation rows: external
    /// integration tests stage fixtures through it.
    pub fn agents_mut(&mut self) -> &mut PaneAgents {
        &mut self.sessions.current.agents
    }

    /// Rebuild the returned-delegation rows from the session transcript when
    /// its revision moved, then pull the pane cursor back inside the rebuilt
    /// rows so an emptied or shortened list never leaves it pointing past the
    /// end. The session call borrows the transcript and the agents as disjoint
    /// fields inside one step; this method is also the seam external
    /// integration tests trigger a rebuild through.
    pub fn refresh_agents(&mut self) {
        self.sessions.current.refresh_agents();
        let len = pane_rows(self).len();
        self.ui.agents_pane.clamp_cursor(len);
        // The pane's cursor is completed by the open as much as by an arrow, and
        // a cursor standing on a running child names the child the footer strip
        // should show. Only a strip with no choice of its own is seeded: a
        // selection the user made in the strip is theirs to keep until an arrow
        // lands the cursor on a running child, which moves the strip there.
        if self.ui.navigation.pane == Pane::Agents && self.ui.fleet.selected().is_none() {
            self.ui
                .fleet
                .set_selected(self.running_child_index_at_cursor());
        }
    }

    /// The footer strip row of the running child the /agents pane cursor
    /// stands on, and None when the cursor stands on any other row: a returned
    /// delegation or a delegatable type names no child the strip holds.
    fn running_child_index_at_cursor(&self) -> Option<usize> {
        let rows = pane_rows(self);
        let selected = self
            .ui
            .agents_pane
            .cursor()
            .min(rows.len().saturating_sub(1));
        match rows.get(selected) {
            Some(AgentRow::Running(entry)) => self
                .sessions
                .current
                .capabilities
                .fleet
                .entries
                .iter()
                .position(|child| child.agent_id == entry.agent_id),
            _ => None,
        }
    }

    /// Move the /agents pane cursor by a signed delta over the pane's rows in
    /// screen order, and mirror the footer strip's selection when the cursor
    /// lands on a running child, so the two highlights never point at
    /// different children. A cursor on any other row leaves the strip's own
    /// selection alone: the strip answers Shift+Up/Down, and clearing it here
    /// would erase a choice the user made there.
    pub fn move_agents_cursor(&mut self, delta: i32) {
        {
            let rows = pane_rows(self);
            self.ui.agents_pane.move_cursor(delta, rows.len());
        }
        if let Some(index) = self.running_child_index_at_cursor() {
            self.ui.fleet.set_selected(Some(index));
        }
    }

    /// The working transcript, mutably borrowed for fixture setup and the
    /// rebuild paths that inject resident frames. The write handle matches the
    /// read handle so test fixtures reach the conversation the same way the
    /// read assertions do instead of threading the session value.
    #[cfg(test)]
    pub(crate) fn transcript_mut(&mut self) -> &mut transcript::Transcript {
        &mut self.sessions.current.transcript
    }

    /// True while a run is in flight and not paused for approval. Excludes
    /// Waiting (the spinner stops while a card is up).
    pub fn agent_busy(&self) -> bool {
        matches!(
            self.sessions.current.run,
            RunState::Running(_) | RunState::Cancelling(_)
        )
    }

    /// True while a direct shell command is running or being stopped. It is
    /// a separate lifecycle from a model run, so the spinner and the run
    /// clock stay idle; the Esc key and the status bar read it directly.
    pub fn shell_run_active(&self) -> bool {
        self.sessions.current.shell.is_active()
    }

    /// The wall-clock start of the active run, or None when idle.
    pub fn run_started(&self) -> Option<Instant> {
        self.sessions.current.run.started_at()
    }

    /// True only while the user cancelled and the run is resolving.
    pub fn cancelling(&self) -> bool {
        self.sessions.current.run.is_cancelling()
    }

    /// Whether the session holds a live engine connection handle, so the
    /// send paths can enqueue commands. The handle survives a driver that
    /// dropped under ConnectionStatus::Lost, so this reports the handle's
    /// presence, not the driver's health.
    pub fn has_connection(&self) -> bool {
        self.sessions.current.connection.is_some()
    }

    /// The request id of the active run, or None when idle.
    pub fn active_run_req_id(&self) -> Option<RequestId> {
        self.sessions.current.run.request_id()
    }

    /// Borrow the streaming progress of the active run, or None when idle.
    /// Render paths read through this; the run-scoped preview does not exist
    /// outside a run.
    pub(crate) fn run_progress(&self) -> Option<&RunProgress> {
        self.sessions.current.run.progress()
    }

    /// Mutably borrow the streaming progress, or None when idle. Write paths
    /// during a run go through this; callers that cannot be idle take it and
    /// expect an active run.
    pub(crate) fn run_progress_mut(&mut self) -> Option<&mut RunProgress> {
        self.sessions.current.run.progress_mut()
    }

    /// Cancel the run in flight because the process is stopping.
    ///
    /// A signal ends the process, not the session: the run is cancelled so
    /// the lease release that follows does not wait for a turn nobody is
    /// watching. An idle app has nothing to cancel, and asking the driver to
    /// abort a run that does not exist would record a cancellation for work
    /// that never started.
    pub(crate) fn stop_for_signal(&mut self) {
        if self.agent_busy() {
            self.abort_run();
        }
    }

    /// Quit the session. Aborts an active run or shell command first so
    /// the release path does not wait for a turn nobody is watching, then
    /// sets the quit flag. Shared by the double ctrl+D gesture and /exit.
    pub(crate) fn request_quit(&mut self) {
        if self.agent_busy() || self.shell_run_active() {
            self.abort_run();
        }
        self.ui.quit = true;
    }

    /// Whether a text field other than the main input box is capturing
    /// keys: a search box, a picker filter, the status-name editor, a typed
    /// permission rule, an approval or ask prompt, or the artifact editor.
    /// The exit chord must not fire in any of these.
    pub(crate) fn captures_text_input(&self) -> bool {
        self.ui.transcript_view.search_input_mode()
            || self.ui.navigation.status_pane.name_edit.is_some()
            || self.ui.navigation.palette.open
            || self.ui.navigation.resume_picker.open
            || self.ui.navigation.skill_picker.open
            || self.ui.permission_pane.input.is_active()
            || !self.workflow.artifact.mode().is_normal()
            || self.approval().is_some()
            || self.ask_question().is_some()
    }

    /// Test seam: transition to Running with a specific request id.
    /// Replaces the old direct agent_busy write that bypassed the state
    /// machine.
    #[cfg(test)]
    pub fn start_run_for_test(&mut self, req_id: u64) {
        self.sessions
            .current
            .run
            .start(RequestId(req_id), Instant::now());
        // A running agent flips the tail fold group to active; recompute the
        // cache here because no rebuild follows a lines-built transcript.
        let groups =
            compute_fold_groups(self.sessions.current.transcript.lines(), self.agent_busy());
        *self.sessions.current.transcript.fold_groups_mut() = groups;
    }
}

impl Debug for App {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("screen", &self.ui.navigation.screen)
            .field("stage", &self.workflow.stage)
            .field("pane", &self.ui.navigation.pane)
            .field("viewport", &self.ui.navigation.viewport)
            .field("transcript_len", &self.sessions.current.transcript.len())
            .field("agent_busy", &self.agent_busy())
            .field("prompt", &self.sessions.current.prompt)
            .field("quit", &self.ui.quit)
            .finish()
    }
}

#[cfg(test)]
mod tests;
