//! Session-picker keys (the /resume picker). Extracted from keys.rs to keep
//! that module under the file-size gate. See keys::handle_working for the
//! dispatch routing. Type to filter by title, prompt, project, or session
//! id; Up/Down navigate, Enter resumes the selection (in-process swap), Esc
//! closes. Follows the palette key shape so muscle memory transfers.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::input::queue::InputItem;
use crate::state::{App, Pane};
use crate::view::resume_picker::state::WorkspaceScope;

pub(super) fn handle_resume_picker(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Esc => {
            app.ui.navigation.resume_picker.close();
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Up => app.ui.navigation.resume_picker.prev(),
        KeyCode::Down => app.ui.navigation.resume_picker.next(),
        KeyCode::Enter => {
            let selected = app.ui.navigation.resume_picker.selected().cloned();
            match selected {
                // A held row stays selected but Enter does not switch: the
                // user reads the hint on the second line and acts on it.
                Some(row) if !row.availability.is_free() => {}
                // A session recorded in another workspace is not switched
                // in-process: the user gets the command that runs there.
                Some(row) if row.workspace == WorkspaceScope::Other => {
                    app.ui.navigation.resume_picker.close();
                    app.ui.navigation.pane = Pane::Transcript;
                    app.copy_workspace_resume(&row);
                }
                Some(row) => {
                    let sid = row.sid_str;
                    app.ui.navigation.resume_picker.close();
                    app.ui.navigation.pane = Pane::Transcript;
                    if app.agent_busy() {
                        app.ui
                            .input
                            .queue
                            .push(InputItem::Command(format!("/resume {sid}")));
                        app.system_line(app.deferred_command_message(&format!("resume {sid}")));
                    } else {
                        app.ui
                            .input
                            .queue
                            .insert(0, InputItem::Command(format!("/resume {sid}")));
                        app.system_line(app.resume_switch_message(&sid));
                    }
                }
                None => {
                    if !app.ui.navigation.resume_picker.query.is_empty() {
                        let q = app.ui.navigation.resume_picker.query.trim().to_string();
                        app.ui.navigation.resume_picker.close();
                        app.ui.navigation.pane = Pane::Transcript;
                        if app.agent_busy() {
                            app.ui
                                .input
                                .queue
                                .push(InputItem::Command(format!("/resume {q}")));
                            app.system_line(app.deferred_command_message(&format!("resume {q}")));
                        } else {
                            app.run_resume(Some(&q));
                        }
                    }
                }
            }
        }
        KeyCode::Backspace => {
            if app.ui.navigation.resume_picker.query.is_empty() {
                app.ui.navigation.resume_picker.close();
                app.ui.navigation.pane = Pane::Transcript;
            } else {
                app.ui.navigation.resume_picker.pop();
            }
        }
        KeyCode::Char(c)
            if k.modifiers.contains(KeyModifiers::CONTROL) && matches!(c, 'a' | 'A') =>
        {
            app.ui.navigation.resume_picker.toggle_workspaces();
        }
        KeyCode::Char(c)
            if !c.is_control()
                && !k
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            app.ui.navigation.resume_picker.push(c)
        }
        _ => {}
    }
}
