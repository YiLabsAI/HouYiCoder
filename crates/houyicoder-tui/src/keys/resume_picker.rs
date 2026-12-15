//! Session-picker keys (the /resume picker). Extracted from keys.rs to keep
//! that module under the file-size gate. See keys::handle_working for the
//! dispatch routing. Type to filter by title, prompt, project, or session
//! id; Up/Down navigate, Enter resumes the selection (in-process swap), Esc
//! closes. Follows the palette key shape so muscle memory transfers.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::input::queue::InputItem;
use crate::state::{App, Pane};

pub(super) fn handle_resume_picker(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Esc => {
            app.ui.navigation.resume_picker.close();
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Up => app.ui.navigation.resume_picker.prev(),
        KeyCode::Down => app.ui.navigation.resume_picker.next(),
        KeyCode::Enter => {
            // A held row stays selected but Enter does not switch: the user
            // reads the hint on the second line and acts on it (close the
            // process or fork).
            let free = app
                .ui
                .navigation
                .resume_picker
                .selected()
                .is_some_and(|r| r.availability.is_free());
            if free {
                if let Some(row) = app
                    .ui
                    .navigation
                    .resume_picker
                    .selected()
                    .map(|r| r.sid_str.clone())
                {
                    app.ui.navigation.resume_picker.close();
                    app.ui.navigation.pane = Pane::Transcript;
                    if app.agent_busy() {
                        app.ui
                            .input
                            .queue
                            .push(InputItem::Command(format!("/resume {row}")));
                        app.system_line(app.deferred_command_message(&format!("resume {row}")));
                    } else {
                        app.ui
                            .input
                            .queue
                            .insert(0, InputItem::Command(format!("/resume {row}")));
                        app.system_line(app.resume_switch_message(&row));
                    }
                }
            } else if !app.ui.navigation.resume_picker.query.is_empty() {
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
