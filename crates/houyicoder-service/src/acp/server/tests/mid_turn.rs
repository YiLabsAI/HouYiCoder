//! Frames a live turn cannot serve for its own session, and a cross-session
//! steer issued while that turn runs. The turn owns the session's inbound
//! mailbox, so a request for the same session is answered busy, and a steer
//! for another session is ignored, rather than ending the connection or
//! contaminating the live run.

use super::*;
use crate::acp::server::ConnectionState;

/// A load for the session whose turn is live names a request the turn cannot
/// serve, since the turn owns the session's inbound mailbox. It is answered
/// busy and the connection survives; the running turn still completes. A new
/// session never reaches this path: the dispatch loop builds it beside the
/// running session.
#[tokio::test]
async fn test_load_during_run_busy() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    send(
        &tx,
        &AcpRequest::new(
            7,
            "session/load",
            json!({ "sessionId": session.to_string(), "cwd": "/tmp" }),
        ),
    )
    .await;
    let error = recv_acp_error(&mut rx).await;
    assert_eq!(
        error.message,
        "a turn is already running; retry after it completes"
    );

    // The turn is untouched: releasing the tool lets it finish end to end.
    drop(release_tx);
    let result = recv_prompt_result(&mut rx, 1).await;
    assert_eq!(result["stopReason"].as_str(), Some("end_turn"));

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// The session-target predicate gates both mid-turn steering and cancel: a
/// notification or request naming another live session is not this server's,
/// while a bare one or one naming this session is. This is the guard that
/// keeps one session's steer or mode change off another session's run.
#[tokio::test]
async fn test_session_target_predicate() {
    let session = SessionId::new();
    let other = SessionId::new();
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let (runner, _entered, _release) = blocking_runner();
    let srv = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session);

    let self_notif = AcpNotification::new(
        "session/inject",
        json!({ "sessionId": session.to_string() }),
    );
    let bare_notif = AcpNotification::new("session/inject", json!({}));
    let other_notif =
        AcpNotification::new("session/inject", json!({ "sessionId": other.to_string() }));
    assert!(srv.notification_targets_self(&self_notif));
    assert!(srv.notification_targets_self(&bare_notif));
    assert!(!srv.notification_targets_self(&other_notif));

    let self_req = AcpRequest::new(
        1,
        "session/set_mode",
        json!({ "sessionId": session.to_string() }),
    );
    let bare_req = AcpRequest::new(2, "session/set_mode", json!({}));
    let other_req = AcpRequest::new(
        3,
        "session/set_mode",
        json!({ "sessionId": other.to_string() }),
    );
    assert!(srv.request_targets_self(&self_req));
    assert!(srv.request_targets_self(&bare_req));
    assert!(!srv.request_targets_self(&other_req));
}

/// A bare frame is unambiguous only while one session is live. Once a second
/// session joins the connection, a frame naming no session must not be taken
/// as this server's, or a bare cancel from a sibling would abort this run.
#[tokio::test]
async fn test_bare_frame_two_sessions() {
    let session = SessionId::new();
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let (runner, _entered, _release) = blocking_runner();
    let mut srv = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session);
    let bare_cancel = AcpNotification::new("session/cancel", json!({}));

    // A server driven alone (a sole scope) treats the bare frame as its own,
    // which is the single-session contract a plain client relies on.
    assert!(srv.notification_targets_self(&bare_cancel));

    // Two sessions now share the connection: the same bare frame no longer
    // names this server, so a steer or cancel is not misapplied here.
    let shared = ConnectionState::new();
    shared.on_session_opened();
    shared.on_session_opened();
    srv.adopt_connection(shared);
    assert!(!srv.notification_targets_self(&bare_cancel));
}

/// A line that parses as no known frame is answered on the null id while a turn
/// runs, so the parse error never lands on a real request's id (a client may
/// use zero) and the running turn still completes.
#[tokio::test]
async fn test_unparsable_during_run() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);
    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");

    tx.send("{ this is not a frame\n".to_string())
        .await
        .expect("send");
    let error = recv_acp_error(&mut rx).await;
    assert!(
        error.message.to_lowercase().contains("parse"),
        "the unparsable frame is answered with a parse error: {error:?}"
    );

    // The live turn is untouched: it still finishes end to end.
    drop(release_tx);
    let result = recv_prompt_result(&mut rx, 1).await;
    assert_eq!(result["stopReason"].as_str(), Some("end_turn"));

    drop(tx);
    handle.await.expect("join").expect("clean close");
}
