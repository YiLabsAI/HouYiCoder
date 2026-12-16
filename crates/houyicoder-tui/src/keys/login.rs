//! Login + console screen key handlers. Split from keys.rs so that file
//! stays under the size gate.

use crossterm::event::{KeyCode, KeyEvent};
use houyicoder_protocol::frontend::LoginMode;
use houyicoder_protocol::frontend::status::SANDBOX_LABEL_LOCAL;

use crate::state::{App, Screen};

/// Login screen keys: 1 = SSO, 2 = API key, 3 = local. All modes land on
/// Working: you arrive on the same surface you type into, with a welcome-back
/// line as the first transcript line. The review console is reachable via
/// /console, not a forced gate. Esc quits.
pub fn handle_login(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Char('1') | KeyCode::Char('s') => {
            app.ui.navigation.login_mode = Some(LoginMode::Sso);
            land_on_working(app);
        }
        KeyCode::Char('2') | KeyCode::Char('a') => {
            app.ui.navigation.login_mode = Some(LoginMode::ApiKey);
            land_on_working(app);
        }
        KeyCode::Char('3') | KeyCode::Char('l') => {
            app.ui.navigation.login_mode = Some(LoginMode::Local);
            if app.sessions.current.connection.is_none() {
                app.sessions.current.sandbox = SANDBOX_LABEL_LOCAL.to_string();
            }
            land_on_working(app);
        }
        KeyCode::Esc | KeyCode::Char('q') => app.ui.quit = true,
        _ => {}
    }
}

fn land_on_working(app: &mut App) {
    app.ui.navigation.screen = Screen::Working;
}

/// Console review keys (review-node console): Up/Down move focus, a/Enter sign off, r
/// rejects (writes back to org eval, stub), p replays the focused finding,
/// Enter (on an empty queue) or Esc -> working / quit.
pub fn handle_console(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Up => app.console_focus_up(),
        KeyCode::Down => app.console_focus_down(),
        KeyCode::Char('a') => {
            app.signoff_focused("you", "now");
            app.system_line("finding approved -> decision log (stub)");
        }
        KeyCode::Enter => {
            if app.console_len() == 0
                || app.workflow.review.findings[app.workflow.review.focus].resolved()
            {
                app.ui.navigation.screen = Screen::Working;
            } else {
                app.signoff_focused("you", "now");
                app.system_line("finding approved -> decision log (stub)");
            }
        }
        KeyCode::Char('r') => {
            if let Some(note) = app.reject_focused("you", "now") {
                app.system_line(note);
            }
        }
        KeyCode::Char('p') => {
            if let Some(r) = app.workflow.review.findings.get(app.workflow.review.focus) {
                app.system_line(format!("replay -> {} (stub)", r.section_id));
            }
        }
        KeyCode::Esc | KeyCode::Char('q') => app.ui.quit = true,
        _ => {}
    }
}
