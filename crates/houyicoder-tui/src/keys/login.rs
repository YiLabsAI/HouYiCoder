//! Login screen key handler. Split from keys.rs so that file stays under the
//! size gate.

use crossterm::event::{KeyCode, KeyEvent};
use houyicoder_protocol::frontend::LoginMode;
use houyicoder_protocol::frontend::status::SANDBOX_LABEL_LOCAL;

use crate::state::{App, Screen};

/// Login screen keys: 1 = SSO, 2 = API key, 3 = local. All modes land on
/// Working: you arrive on the same surface you type into, with a welcome-back
/// line as the first transcript line. Esc quits.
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
