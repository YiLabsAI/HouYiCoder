use super::*;
use crate::agent_message::SessionMessage;
use crate::session::SessionConnection;
use std::sync::mpsc::channel;
#[test]
fn test_palette_nav_no_panic() {
    let mut app = test_app();
    app.open_palette();
    app.palette_up();
    app.palette_down();
    app.palette_push('a');
    app.palette_pop();
}

#[test]
fn test_app_debug_format() {
    let app = test_app();
    drop(format!("{app:?}"));
}

#[test]
fn test_has_connection_reports_presence() {
    let mut app = test_app();
    assert!(!app.has_connection());
    let (_tx, rx) = channel::<SessionMessage>();
    app.sessions.current.connection = Some(SessionConnection::from_receiver(rx));
    assert!(app.has_connection());
}
