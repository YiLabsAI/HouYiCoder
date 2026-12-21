//! /mcp pane key behavior: the two levels' navigation grammar, the detail
//! scroll, and the row gating that refuses an action key its selected row
//! does not support before anything is sent.

use crossterm::event::KeyCode;
use houyicoder_protocol::envelope::{ClientFrame, RequestId};
use houyicoder_protocol::frontend::FrontendRequest;
use houyicoder_protocol::mcp::{
    McpConfigScope, McpConnectionState, McpServerDetailView, McpServerStatusView,
};

use crate::composition;
use crate::keys::handle_working;
use crate::state::{App, Pane, Screen};
use crate::test_harness::{
    TransportEvent, assert_pane_navigation_grammar, char_key, key, live_session, render_text,
    wait_for_request,
};
use crate::view::navigation::{KeyLabel, key_text};

fn row(name: &str, state: McpConnectionState, locked: bool) -> McpServerStatusView {
    let stderr: Vec<String> = (0..40).map(|i| format!("diagnostic line {i}")).collect();
    McpServerStatusView {
        name: name.into(),
        scope: McpConfigScope::User,
        state,
        server_version: None,
        tool_count: 1,
        resource_count: 0,
        has_instructions: false,
        recent_stderr: stderr,
        detail: McpServerDetailView {
            endpoint: "fake-server".into(),
            header_names: Vec::new(),
            tools: Vec::new(),
            instructions_preview: None,
            untrusted_lock: locked,
        },
    }
}

fn pane_app(rows: Vec<McpServerStatusView>) -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Mcp;
    app.ui.panes.mcp_pane.mark_pending(RequestId(1));
    app.ui.panes.mcp_pane.apply_status(RequestId(1), rows);
    app
}

/// The list grammar: Down and Up move the cursor, Enter opens the detail,
/// Esc returns to the list, and a second Esc closes the pane.
#[test]
fn test_list_keys_navigate() {
    let mut app = pane_app(vec![
        row("alpha", McpConnectionState::Connected, false),
        row("beta", McpConnectionState::Connected, false),
    ]);
    assert_pane_navigation_grammar(
        &mut app,
        |app| app.ui.panes.mcp_pane.cursor,
        |app| usize::from(app.ui.panes.mcp_pane.level),
        |app| app.ui.panes.mcp_pane.rows.is_empty(),
        &format!("{} scroll", key_text(KeyLabel::UpDown)),
    );
}

/// In the detail, Up and Down scroll the body rather than moving the list
/// cursor, so the row the detail shows never changes under the keys.
#[test]
fn test_detail_keys_scroll_body() {
    let mut app = pane_app(vec![row("alpha", McpConnectionState::Connected, false)]);
    app.ui.panes.mcp_pane.open_detail();
    let before = render_text(&app, 80, 24);
    assert!(
        before.contains("transport"),
        "the body starts at its top: {before}"
    );
    handle_working(&mut app, key(KeyCode::PageDown));
    let after = render_text(&app, 80, 24);
    assert!(
        !after.contains("transport  fake-server"),
        "the body scrolled past its top: {after}"
    );
    assert_eq!(
        app.ui.panes.mcp_pane.cursor, 0,
        "the list cursor never moved"
    );
    handle_working(&mut app, key(KeyCode::PageUp));
    let restored = render_text(&app, 80, 24);
    assert!(
        restored.contains("transport  fake-server"),
        "paging back returns to the top: {restored}"
    );
}

/// A locked row refuses both action keys: nothing is sent and nothing is
/// marked pending, so the pane stays exactly as it was.
#[test]
fn test_locked_row_blocks_actions() {
    let (mut app, events) = live_session();
    app.ui.navigation.pane = Pane::Mcp;
    app.ui.panes.mcp_pane.mark_pending(RequestId(1));
    app.ui.panes.mcp_pane.apply_status(
        RequestId(1),
        vec![row(
            "gated",
            McpConnectionState::Disabled {
                reason: "the workspace is not trusted".into(),
            },
            true,
        )],
    );
    handle_working(&mut app, char_key('r'));
    handle_working(&mut app, char_key('t'));
    assert!(
        app.ui.panes.mcp_pane.pending.is_none(),
        "a refused key sends nothing"
    );
    let mut saw_action = false;
    while let Ok(TransportEvent::Frame(frame)) = events.try_recv() {
        if let Ok(ClientFrame::Request(env)) = serde_json::from_str::<ClientFrame>(&frame)
            && matches!(
                env.payload,
                FrontendRequest::McpReconnect { .. } | FrontendRequest::McpSetEnabled { .. }
            )
        {
            saw_action = true;
        }
    }
    assert!(!saw_action, "no action frame left the transport");
}

/// A user-disabled row refuses the reconnect but still toggles, and a live
/// row sends both: the pane only offers what its row can act on.
#[test]
fn test_row_actions_send_queries() {
    let (mut app, events) = live_session();
    app.ui.navigation.pane = Pane::Mcp;
    app.ui.panes.mcp_pane.mark_pending(RequestId(1));
    app.ui.panes.mcp_pane.apply_status(
        RequestId(1),
        vec![
            row(
                "off",
                McpConnectionState::Disabled {
                    reason: "disabled by the user".into(),
                },
                false,
            ),
            row("live", McpConnectionState::Connected, false),
        ],
    );
    // The user-disabled row: no reconnect to ask for.
    handle_working(&mut app, char_key('r'));
    assert!(
        app.ui.panes.mcp_pane.pending.is_none(),
        "a disabled row has nothing to reconnect"
    );
    // The same row's toggle is an enable request.
    handle_working(&mut app, char_key('t'));
    assert!(
        app.ui.panes.mcp_pane.pending.is_some(),
        "the toggle is pending"
    );
    wait_for_request(&events, |payload| {
        matches!(
            payload,
            FrontendRequest::McpSetEnabled { name, enabled } if name == "off" && *enabled
        )
    });
    // The connected row: reconnect asks for a fresh handshake.
    handle_working(&mut app, key(KeyCode::Down));
    handle_working(&mut app, char_key('r'));
    wait_for_request(
        &events,
        |payload| matches!(payload, FrontendRequest::McpReconnect { name } if name == "live"),
    );
}

/// While the pane is open its surface retracts the input box, so a letter
/// key neither types nor acts: the pane consumes what it owns and drops the
/// rest, the same contract as the sibling panes.
#[test]
fn test_unbound_letter_ignored() {
    let mut app = pane_app(vec![row("alpha", McpConnectionState::Connected, false)]);
    handle_working(&mut app, char_key('x'));
    assert!(
        app.ui.panes.mcp_pane.pending.is_none(),
        "an unbound letter sends nothing"
    );
    assert!(
        app.ui.input.editor.is_empty(),
        "the pane retracts the input box"
    );
}
