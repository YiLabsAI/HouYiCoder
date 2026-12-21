//! Card reason content, notice styling, and mid-turn config switching.

use super::*;
use houyicoder_protocol::acpx::SESSION_STEER;

/// A session/set_mode arriving while a turn is live is answered in place;
/// the turn continues without reconnecting.
#[tokio::test]
async fn test_mode_switch_during_turn() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    let echo = recv(&mut rx).await;
    assert!(echo.contains("user_message_chunk"), "prompt echo: {echo}");

    let params = json!({"sessionId": session.to_string(), "modeId": "manual"});
    send(&tx, &AcpRequest::new(2, "session/set_mode", params)).await;
    let notif = recv(&mut rx).await;
    assert!(notif.contains(r#""currentModeId":"manual""#), "{notif}");
    let reply = recv(&mut rx).await;
    assert!(reply.contains(r#""id":2"#), "set_mode reply: {reply}");

    let _ = release_tx.send(());
    let result = recv_prompt_result(&mut rx, 1).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A second session/prompt arriving while a turn is live is refused with
/// InvalidRequest; the original turn is not disturbed.
#[tokio::test]
async fn test_prompt_rejected_during_turn() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    let echo = recv(&mut rx).await;
    assert!(echo.contains("user_message_chunk"), "prompt echo: {echo}");

    send(&tx, &prompt_request(session, 2)).await;
    let rejected = recv(&mut rx).await;
    assert!(rejected.contains(r#""id":2"#), "{rejected}");
    assert!(
        rejected.contains(r#""code":-32001"#),
        "retryable busy code: {rejected}"
    );
    assert!(rejected.contains("a turn is already running"), "{rejected}");

    let _ = release_tx.send(());
    let result = recv_prompt_result(&mut rx, 1).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// An initialize request carrying _meta.acpx tells the server the client
/// understands extension notifications, so notices ride both channels.
#[test]
fn test_client_acpx_detected() {
    let session = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let mut server = AcpServer::new(
        Arc::new(AcpAdapter::new(
            AcpxCapabilities::default(),
            1,
            SessionLeaseStore::new(),
        )),
        runner,
        Arc::new(DefaultModeGate::new()),
        session,
    );
    assert!(!server.client_acpx, "starts false");
    let req = AcpRequest::new(1, "initialize", json!({"_meta": {"acpx": {}}}));
    server.note_client_acpx(&req);
    assert!(server.client_acpx, "set after acpx negotiation");
}

/// A notice sent when the client negotiated acpx reaches both the standard
/// session/update channel and the extension channel.
#[tokio::test]
async fn test_notice_sends_acpx_channel() {
    let session = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let mut server = AcpServer::new(
        Arc::new(AcpAdapter::new(
            AcpxCapabilities::default(),
            1,
            SessionLeaseStore::new(),
        )),
        runner,
        Arc::new(DefaultModeGate::new()),
        session,
    );
    server.client_acpx = true;
    let (_client_tx, server_rx) = mpsc::channel::<String>(16);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(16);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    server
        .push_notice(
            &mut io,
            &UserNoticeEvent {
                message: "sandbox widened".into(),
            },
        )
        .await
        .expect("push_notice");
    let first = recv(&mut client_rx).await;
    assert!(
        first.contains("agent_message_chunk"),
        "session/update first: {first}"
    );
    assert!(first.contains("sandbox widened"), "{first}");
    let second = recv(&mut client_rx).await;
    assert!(
        second.contains("_acpx/context/user_notice"),
        "acpx notification second: {second}"
    );
    assert!(second.contains("sandbox widened"), "{second}");
}

/// A notice sent when the client did not negotiate acpx reaches only the
/// standard session/update channel, not the extension channel.
#[tokio::test]
async fn test_notice_skips_acpx_channel() {
    let session = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let server = AcpServer::new(
        Arc::new(AcpAdapter::new(
            AcpxCapabilities::default(),
            1,
            SessionLeaseStore::new(),
        )),
        runner,
        Arc::new(DefaultModeGate::new()),
        session,
    );
    let (_client_tx, server_rx) = mpsc::channel::<String>(16);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(16);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    server
        .push_notice(
            &mut io,
            &UserNoticeEvent {
                message: "directory refused".into(),
            },
        )
        .await
        .expect("push_notice");
    let first = recv(&mut client_rx).await;
    assert!(first.contains("agent_message_chunk"), "{first}");
    assert!(
        timeout(Duration::from_millis(50), client_rx.recv())
            .await
            .is_err(),
        "no second frame without acpx"
    );
}

/// A durable record with no standard session/update variant, the compaction
/// boundary a client renders as a CompactionUpdate, reaches an acpx client on
/// the extension channel after its standard record is skipped.
#[tokio::test]
async fn test_compaction_reaches_acpx_channel() {
    let session = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let mut server = AcpServer::new(
        Arc::new(AcpAdapter::new(
            AcpxCapabilities::default(),
            1,
            SessionLeaseStore::new(),
        )),
        runner,
        Arc::new(DefaultModeGate::new()),
        session,
    );
    server.client_acpx = true;
    let (_client_tx, server_rx) = mpsc::channel::<String>(16);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(16);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    let entry = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::CompactionBoundary {
            checkpoint: CheckpointId::new(),
            pre_tokens: 1000,
            post_tokens: 300,
            duration_ms: None,
            origin: None,
        },
    };
    server
        .push_durable_event(&mut io, &entry)
        .await
        .expect("push_durable_event");
    let frame = recv(&mut client_rx).await;
    assert!(
        frame.contains("_acpx/context/compaction_boundary"),
        "compaction boundary on the extension channel: {frame}"
    );
    assert!(frame.contains("\"postTokens\":300"), "{frame}");
}

/// The same compaction record does not reach a client that did not negotiate
/// acpx, because it has no standard session/update variant to carry it.
#[tokio::test]
async fn test_compaction_skipped_without_acpx() {
    let session = SessionId::new();
    let runner = runner_with(FakeProvider::text("ok"), ToolRegistry::new());
    let mut server = AcpServer::new(
        Arc::new(AcpAdapter::new(
            AcpxCapabilities::default(),
            1,
            SessionLeaseStore::new(),
        )),
        runner,
        Arc::new(DefaultModeGate::new()),
        session,
    );
    let (_client_tx, server_rx) = mpsc::channel::<String>(16);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(16);
    let mut io = from_line_channels(server_rx, server_tx).into_session();
    let entry = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::CompactionBoundary {
            checkpoint: CheckpointId::new(),
            pre_tokens: 1000,
            post_tokens: 300,
            duration_ms: None,
            origin: None,
        },
    };
    server
        .push_durable_event(&mut io, &entry)
        .await
        .expect("push_durable_event");
    assert!(
        timeout(Duration::from_millis(50), client_rx.recv())
            .await
            .is_err(),
        "no extension frame without acpx"
    );
}

/// A session/set_mode arriving while a permission card is pending is
/// answered in place; the card stays up and the turn resumes after the
/// verdict.
#[tokio::test]
async fn test_set_mode_during_permission() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(guarded_runner(), session);

    send(&tx, &prompt_request(session, 1)).await;
    let ask = recv_ask(&mut rx).await;

    let params = json!({"sessionId": session.to_string(), "modeId": "manual"});
    send(&tx, &AcpRequest::new(2, "session/set_mode", params)).await;
    let notif = recv(&mut rx).await;
    assert!(notif.contains(r#""currentModeId":"manual""#), "{notif}");
    let reply = recv(&mut rx).await;
    assert!(reply.contains(r#""id":2"#), "set_mode reply: {reply}");

    send(&tx, &allow_once(ask.id.clone())).await;
    let result = recv_prompt_result(&mut rx, 1).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// User text injected while a turn is live steers the run: it is enqueued and
/// drained at the next turn boundary, so it reaches the model as a mid-turn
/// input rather than starting a parallel run. Run once per accepted method:
/// the bare session/inject form and the extension method a standard client
/// sends, which the live branch must accept the same way.
async fn steer_reaches_turn(method: &str) {
    let session = SessionId::new();
    let events = TurnEvents::new();
    let (runner, entered, release) = blocking_runner_live(&events);
    let stream = events.subscribe();
    let (handle, tx, mut rx) = spawn_server_events(runner, session, Some(stream), None);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    let echo = recv(&mut rx).await;
    assert!(echo.contains("user_message_chunk"), "prompt echo: {echo}");

    // Enqueue steering text while the tool holds the run, then release the
    // tool. The engine drains the queue at the turn boundary before the next
    // model call and appends the text as a mid-turn input the stream reports.
    let inject = AcpNotification::new(
        method,
        json!({ "sessionId": session.to_string(), "text": "also cover tests" }),
    );
    send(&tx, &inject).await;
    // A following request that is answered proves the inject frame ahead of it
    // was already read and enqueued, so the release below cannot outrun it.
    let fence = AcpRequest::new(
        9,
        "session/set_mode",
        json!({ "sessionId": session.to_string(), "modeId": "manual" }),
    );
    send(&tx, &fence).await;
    let mut fenced = false;
    while !fenced {
        let line = recv(&mut rx).await;
        if line.contains(r#""id":9"#) {
            fenced = true;
        }
    }
    let _ = release.send(());

    let mut saw_steer = false;
    loop {
        let frame = recv(&mut rx).await;
        if frame.contains("user_message_chunk") && frame.contains("also cover tests") {
            saw_steer = true;
        }
        if frame.contains(r#""id":1"#) && frame.contains("stopReason") {
            break;
        }
    }
    assert!(
        saw_steer,
        "{method} reached the transcript as a mid-turn input"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// The bare session/inject method steers a live turn.
#[tokio::test]
async fn test_inject_steers_running_turn() {
    steer_reaches_turn("session/inject").await;
}

/// The extension steering method steers a live turn too; a client that uses
/// the namespaced form must not have its text dropped while the run is busy.
#[tokio::test]
async fn test_ext_steer_reaches_turn() {
    steer_reaches_turn(SESSION_STEER).await;
}

/// A steering frame with no text carries nothing to enqueue; the run is not
/// disturbed and no mid-turn user chunk appears beside the prompt echo.
#[tokio::test]
async fn test_steer_without_text_ignored() {
    let session = SessionId::new();
    let events = TurnEvents::new();
    let (runner, entered, release) = blocking_runner_live(&events);
    let stream = events.subscribe();
    let (handle, tx, mut rx) = spawn_server_events(runner, session, Some(stream), None);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    let echo = recv(&mut rx).await;
    assert!(echo.contains("user_message_chunk"), "prompt echo: {echo}");

    let empty = AcpNotification::new(
        "session/inject",
        json!({ "sessionId": session.to_string() }),
    );
    send(&tx, &empty).await;
    let fence = AcpRequest::new(
        9,
        "session/set_mode",
        json!({ "sessionId": session.to_string(), "modeId": "manual" }),
    );
    send(&tx, &fence).await;
    let mut fenced = false;
    while !fenced {
        let line = recv(&mut rx).await;
        if line.contains(r#""id":9"#) {
            fenced = true;
        }
    }
    let _ = release.send(());

    let mut user_chunks = 0;
    loop {
        let frame = recv(&mut rx).await;
        if frame.contains("user_message_chunk") {
            user_chunks += 1;
        }
        if frame.contains(r#""id":1"#) && frame.contains("stopReason") {
            break;
        }
    }
    assert_eq!(
        user_chunks, 0,
        "an empty steering frame adds no mid-turn chunk"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A protocol-level cancel notification aborts the live run and carries no
/// reply of its own; the prompt the run was serving settles on the cancelled
/// stop reason.
#[tokio::test]
async fn test_cancel_request_aborts_turn() {
    let session = SessionId::new();
    let (runner, entered, _release_tx) = blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    let _echo = recv(&mut rx).await;

    let cancel = AcpNotification::new("$/cancel_request", json!({ "requestId": 1 }));
    send(&tx, &cancel).await;

    // A $/cancel_request carries no reply of its own; the observable proof is
    // that the prompt the run was serving now settles cancelled even though the
    // blocking tool was never released.
    let stop = loop {
        let frame = recv(&mut rx).await;
        if frame.contains(r#""id":1"#) && frame.contains("stopReason") {
            let v: Value = serde_json::from_str(&frame).expect("json");
            break v["result"]["stopReason"].as_str().map(str::to_string);
        }
    };
    assert_eq!(
        stop.as_deref(),
        Some("cancelled"),
        "the run settled cancelled"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A $/cancel_request naming a foreign id during a plain running turn does not
/// settle it: no prompt result arrives, and only a later cancel naming the real
/// prompt id ends the turn.
#[tokio::test]
async fn test_cancel_foreign_keeps_turn() {
    let session = SessionId::new();
    let (runner, entered, _release_tx) = blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    let _echo = recv(&mut rx).await;

    let foreign = AcpNotification::new("$/cancel_request", json!({ "requestId": 999 }));
    send(&tx, &foreign).await;
    assert!(
        timeout(Duration::from_millis(100), recv_prompt_result(&mut rx, 1))
            .await
            .is_err(),
        "a foreign-id cancel leaves the turn running"
    );

    let real = AcpNotification::new("$/cancel_request", json!({ "requestId": 1 }));
    send(&tx, &real).await;
    let result = recv_prompt_result(&mut rx, 1).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::Cancelled);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A session/cancel naming another session leaves this session's live turn
/// running: the cancel is that session's to act on, so only a later cancel for
/// this session ends the turn.
#[tokio::test]
async fn test_foreign_cancel_keeps_turn() {
    let session = SessionId::new();
    let (runner, entered, _release_tx) = blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("run entered the blocking tool");
    let _echo = recv(&mut rx).await;

    let other = AcpNotification::new(
        "session/cancel",
        json!({ "sessionId": SessionId::new().to_string() }),
    );
    send(&tx, &other).await;
    assert!(
        timeout(Duration::from_millis(100), recv_prompt_result(&mut rx, 1))
            .await
            .is_err(),
        "a cancel for another session leaves this turn running"
    );

    let mine = AcpNotification::new(
        "session/cancel",
        json!({ "sessionId": session.to_string() }),
    );
    send(&tx, &mine).await;
    let result = timeout(Duration::from_secs(5), recv_prompt_result(&mut rx, 1))
        .await
        .expect("this session's cancel ends the turn");
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::Cancelled);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A session/cancel naming another session while a permission card is up does
/// not decide or end this session's turn: the card stays, so the allow the
/// client then sends runs the tool to a normal end.
#[tokio::test]
async fn test_foreign_cancel_keeps_card() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(guarded_runner(), session);

    send(&tx, &prompt_request(session, 1)).await;
    let ask = recv_ask(&mut rx).await;

    let other = AcpNotification::new(
        "session/cancel",
        json!({ "sessionId": SessionId::new().to_string() }),
    );
    send(&tx, &other).await;
    assert!(
        timeout(Duration::from_millis(100), recv_prompt_result(&mut rx, 1))
            .await
            .is_err(),
        "a cancel for another session leaves the card waiting"
    );

    send(&tx, &allow_once(ask.id.clone())).await;
    let result = timeout(Duration::from_secs(5), recv_prompt_result(&mut rx, 1))
        .await
        .expect("the allow runs the turn to its end");
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A $/cancel_request naming an id other than the running prompt leaves the
/// live turn untouched: a permission card that is up stays up, so the verdict
/// the client then sends still decides the run normally.
#[tokio::test]
async fn test_cancel_foreign_id_ignored() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(guarded_runner(), session);

    send(&tx, &prompt_request(session, 1)).await;
    let ask = recv_ask(&mut rx).await;

    let cancel = AcpNotification::new("$/cancel_request", json!({ "requestId": 999 }));
    send(&tx, &cancel).await;
    send(&tx, &allow_once(ask.id.clone())).await;

    let result = recv_prompt_result(&mut rx, 1).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(
        resp.stop_reason,
        StopReason::EndTurn,
        "a cancel for another id does not end this turn"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A $/cancel_request arriving while a permission card is up ends the turn
/// cancelled and lets the card keep no verdict, the way a session/cancel does.
#[tokio::test]
async fn test_cancel_request_during_permission() {
    let session = SessionId::new();
    let runner = guarded_runner();
    let inspector = runner.clone();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 7)).await;
    let _ask = recv_ask(&mut rx).await;
    let cancel = AcpNotification::new("$/cancel_request", json!({ "requestId": 7 }));
    send(&tx, &cancel).await;

    let result = recv_prompt_result(&mut rx, 7).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::Cancelled);

    let approvals = inspector.store().trajectory_head(session).summary.approvals;
    assert_eq!(approvals.cards, 1, "the card reached the client");
    assert_eq!(approvals.unknown_outcome, 1, "and took no verdict");

    drop(tx);
    handle.await.expect("join").expect("clean close");
}
