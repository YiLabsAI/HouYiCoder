//! Default application state used before runtime services are attached.

use super::*;

use std::cell::Cell;
use std::sync::Arc;

use houyicoder_protocol::frontend::SessionId;

use crate::agents_state::AgentsPaneState;
use crate::fleet::strip_state::FleetStripState;
use crate::hooks_state::HooksPaneState;
use crate::input::Input;
use crate::memory_state::MemoryPaneState;
use crate::notifications::NotificationState;
use crate::permission_pane_state::PermissionPaneState;
use crate::renderer::{PreparedFrame, Renderer};
use crate::resume_picker::SessionPickerState;
use crate::selection::SystemClipboard;
use crate::selections::Selections;
use crate::session::Session;
use crate::session::identity::SessionIdentity;
use crate::sessions::Sessions;
use crate::skill_picker_state::SkillPickerState;
use crate::skills_state::SkillsPaneState;
use crate::state::model_draft::ModelDraft;
use crate::state::{ParkedViewStates, TrajectoryPaneState};
use crate::ui::{Navigation, TerminalState, Ui};

pub fn app() -> App {
    App {
        ui: Ui {
            navigation: Navigation {
                screen: Screen::Login,
                pane: Pane::Transcript,
                viewport: ViewportMode::Working,
                prev_viewport: ViewportMode::Working,
                login_mode: None,
                resume_picker: SessionPickerState::default(),
                palette: PaletteState::default(),
                skill_picker: SkillPickerState::default(),
                status_pane: Default::default(),
            },
            input: Input::default(),
            transcript_view: Default::default(),
            parked_view_states: ParkedViewStates::default(),
            teammate_view: None,
            verbose: false,
            permission_pane: PermissionPaneState::default(),
            skills_pane: SkillsPaneState::default(),
            tasks_pane: Default::default(),
            hooks_pane: HooksPaneState::default(),
            mcp_pane: Default::default(),
            lsp_pane: Default::default(),
            memory: MemoryPaneState::default(),
            agents_pane: AgentsPaneState::default(),
            fleet: FleetStripState::default(),
            model: ModelDraft::default(),
            trajectory: TrajectoryPaneState::default(),
            worktree_pane: Default::default(),
            sandbox_pane: Default::default(),
            displayed_tokens: Cell::new(0),
            last_title: None,
            selection: Selections::default(),
            notifications: NotificationState::default(),
            clipboard: Arc::new(SystemClipboard::new()),
            terminal: TerminalState::default(),
            quit: false,
            notification_wake: Default::default(),
            renderer: Renderer::default(),
            frame: PreparedFrame::default(),
        },
        sessions: Sessions::new(Session::bare(SessionIdentity {
            session_id: SessionId::new("test"),
            working_dir: cwd_string(),
        })),
    }
}
