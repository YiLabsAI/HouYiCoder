//! Permission ask resolution and the frames a connection serves around it:
//! allow and cancel verdicts, mismatched and stray answers, the audited card
//! counts, idle routing, resume edges, and the live child status card.

use super::*;

/// The permission happy path: an allow_once answer resumes the run to its
/// final output, and the approval verdict is durably audited in the session
/// trajectory before the resume applies it.
#[tokio::test]
async fn test_permission_allow_completes() {
    let session = SessionId::new();
    let runner = guarded_runner();
    let inspector = runner.clone();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 4)).await;
    let ask = recv_ask(&mut rx).await;
    send(&tx, &allow_once(ask.id.clone())).await;
    let result = recv_prompt_result(&mut rx, 4).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    let events = inspector.store().trajectory_tail(session);
    assert!(
        events.iter().any(|e| matches!(
            e.event,
            SessionEvent::PermissionDecision {
                verdict: PermissionVerdict::Approved,
                ..
            }
        )),
        "the approval verdict is audited in the trajectory"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A session/cancel that arrives while the card is up ends the turn as
/// cancelled: the client never sends a verdict, so the ask is abandoned and
/// the prompt replies with the cancelled stop reason.
#[tokio::test]
async fn test_ask_cancel_ends_turn() {
    let session = SessionId::new();
    let runner = guarded_runner();
    let inspector = runner.clone();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 5)).await;
    let _ask = recv_ask(&mut rx).await;
    let cancel = AcpNotification::new("session/cancel", json!({"sessionId": session.to_string()}));
    send(&tx, &cancel).await;

    let result = recv_prompt_result(&mut rx, 5).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::Cancelled);

    let approvals = inspector.store().trajectory_head(session).summary.approvals;
    assert_eq!(approvals.cards, 1, "the question still reached the client");
    assert_eq!(approvals.unknown_outcome, 1, "and gave no verdict");

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A response addressed to a different ask id does not decide the pending
/// card: the wait keeps going until the answer for this ask arrives.
#[tokio::test]
async fn test_mismatched_ask_response_ignored() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(guarded_runner(), session);

    send(&tx, &prompt_request(session, 3)).await;
    let ask = recv_ask(&mut rx).await;
    let wrong = allow_once(AcpRequestId::Number(999));
    send(&tx, &wrong).await;
    send(&tx, &allow_once(ask.id.clone())).await;

    let result = recv_prompt_result(&mut rx, 3).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A verdict delivered an instant before the client closes still decides
/// the card: the biased select lets the answer win over the concurrent EOF,
/// so the approval is audited before the connection tears down.
#[tokio::test]
async fn test_close_after_answer_audits() {
    let session = SessionId::new();
    let runner = guarded_runner();
    let inspector = runner.clone();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 7)).await;
    let ask = recv_ask(&mut rx).await;
    send(&tx, &allow_once(ask.id.clone())).await;
    drop(tx);
    drop(rx);
    drop(handle.await);
    let events = inspector.store().trajectory_tail(session);
    assert!(
        events.iter().any(|e| matches!(
            e.event,
            SessionEvent::PermissionDecision {
                verdict: PermissionVerdict::Approved,
                ..
            }
        )),
        "the answer was applied before the close"
    );
}

/// A cancel that ended one turn does not poison the next: the sticky flag
/// resets at prompt start, so a following prompt runs to its normal outcome.
#[tokio::test]
async fn test_prompt_after_cancel_runs() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(guarded_runner(), session);

    send(&tx, &prompt_request(session, 1)).await;
    let _ask = recv_ask(&mut rx).await;
    let cancel = AcpNotification::new("session/cancel", json!({"sessionId": session.to_string()}));
    send(&tx, &cancel).await;
    let first = recv_prompt_result(&mut rx, 1).await;
    let resp: PromptResponse = serde_json::from_value(first).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::Cancelled);

    send(&tx, &prompt_request(session, 2)).await;
    let second = recv_prompt_result(&mut rx, 2).await;
    let resp: PromptResponse = serde_json::from_value(second).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// The idle frame loop routes each shape: a request delegates to the
/// adapter, a malformed line is answered with a parse error, an orphan
/// response is logged without a reply, and a cancel notification aborts the
/// runner. The initialize reply at the end proves the loop kept serving.
#[tokio::test]
async fn test_idle_frames_answered() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(guarded_runner(), session);

    tx.send("not json at all\n".into())
        .await
        .expect("send garbage");
    let error = recv_acp_error(&mut rx).await;
    assert_eq!(error.code, AcpErrorCode::ParseError);

    send(&tx, &AcpResponse::ok(AcpRequestId::Number(99), json!({}))).await;
    send(
        &tx,
        &AcpNotification::new("session/cancel", json!({"sessionId": session.to_string()})),
    )
    .await;
    // An idle steering inject takes the non-cancel branch: it is enqueued for
    // the next prompt and routed to the adapter, exercising that path idle.
    send(
        &tx,
        &AcpNotification::new(
            "session/inject",
            json!({ "sessionId": session.to_string(), "text": "queued between turns" }),
        ),
    )
    .await;
    send(
        &tx,
        &AcpNotification::new(
            SESSION_STEER,
            json!({ "sessionId": session.to_string(), "text": "steer between turns" }),
        ),
    )
    .await;
    send(
        &tx,
        &AcpRequest::new(9, "initialize", serde_json::json!({})),
    )
    .await;
    let reply = recv(&mut rx).await;
    assert!(reply.contains(r#""id":9"#), "{reply}");

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A well-formed request that arrives while a permission card is up is
/// answered on its own id and the card stays pending: the connection may host
/// another session whose frames must not end the ask, so a stray request is
/// routed rather than failing the whole connection closed.
#[tokio::test]
async fn test_stray_request_answered() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(guarded_runner(), session);

    send(&tx, &prompt_request(session, 1)).await;
    let ask = recv_ask(&mut rx).await;
    send(&tx, &AcpRequest::new(9, "bogus", json!({}))).await;
    let error = recv_acp_error(&mut rx).await;
    assert_eq!(error.code, AcpErrorCode::MethodNotFound);

    // The card survived the stray frame: answering it still ends the turn.
    send(&tx, &allow_once(ask.id.clone())).await;
    let result = recv_prompt_result(&mut rx, 1).await;
    let resp: PromptResponse = serde_json::from_value(result).expect("typed prompt response");
    assert_eq!(resp.stop_reason, StopReason::EndTurn);

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// An ask the client abandons is still a card on the durable trail: the
/// question reached the client, so the audit holds it with no verdict rather
/// than reporting that nothing was ever asked.
#[tokio::test]
async fn test_abandoned_ask_counts_card() {
    let session = SessionId::new();
    let runner = guarded_runner();
    let inspector = runner.clone();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    let _ask = recv_ask(&mut rx).await;
    drop(tx);
    drop(rx);
    let failed = handle.await.expect("join");
    assert!(
        failed.is_err(),
        "closing during the ask fails the serve loop"
    );

    let approvals = inspector.store().trajectory_head(session).summary.approvals;
    assert_eq!(approvals.cards, 1, "the client received the question");
    assert_eq!(approvals.unknown_outcome, 1, "and gave no verdict");
    assert_eq!(approvals.denied, 0, "abandoning a card is not a refusal");
}

/// An unknown method arriving while the resume is active is a legal frame: it
/// answers MethodNotFound and the connection stays up, the resumed turn
/// unaffected.
#[tokio::test]
async fn test_unknown_method_during_resume() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = guarded_blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 6)).await;
    let ask = recv_ask(&mut rx).await;
    send(&tx, &allow_once(ask.id.clone())).await;
    // Effect latch: the resumed run is live inside the tool, so the unknown
    // frame arrives while the resume select is still reading.
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("resumed run entered the blocking tool");
    send(&tx, &AcpRequest::new(9, "bogus", json!({}))).await;
    let error = recv_acp_error(&mut rx).await;
    assert_eq!(error.code, AcpErrorCode::MethodNotFound);

    // The resumed turn is untouched and finishes.
    drop(release_tx);
    let result = recv_prompt_result(&mut rx, 6).await;
    assert_eq!(result["stopReason"].as_str(), Some("end_turn"));

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A client that closes after answering the ask, while the resume is still
/// in flight, fails the serve loop with a typed Unavailable error naming
/// the resume phase.
#[tokio::test]
async fn test_client_closed_during_resume() {
    let session = SessionId::new();
    let (runner, entered, release_tx) = guarded_blocking_runner();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    let ask = recv_ask(&mut rx).await;
    send(&tx, &allow_once(ask.id.clone())).await;
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("resumed run entered the blocking tool");
    drop(tx);
    drop(rx);
    let err = handle
        .await
        .expect("join")
        .expect_err("closing during a resume fails the serve loop");
    assert_eq!(err.category, ErrorCategory::Unavailable);
    assert_eq!(err.message, "client closed mid-resume");
    drop(release_tx);
}

/// A cancelled ask is a card nobody answered: the run still stops at the
/// veto, while the audit holds the question as an unknown outcome rather
/// than reporting a denial the client never stated.
#[tokio::test]
async fn test_cancelled_ask_counts_unknown() {
    let session = SessionId::new();
    let runner = guarded_runner();
    let inspector = runner.clone();
    let (handle, tx, mut rx) = spawn_server(runner, session);

    send(&tx, &prompt_request(session, 1)).await;
    let ask = recv_ask(&mut rx).await;
    send(&tx, &cancelled(ask.id.clone())).await;
    drop(tx);
    drop(rx);
    let _served = handle.await.expect("join");

    let approvals = inspector.store().trajectory_head(session).summary.approvals;
    assert_eq!(approvals.cards, 1, "the client received the question");
    assert_eq!(
        approvals.unknown_outcome, 1,
        "a cancelled card states no outcome"
    );
    assert_eq!(approvals.denied, 0, "cancelling is not refusing");
}

/// A child status published on the bus while the parent turn runs reaches the
/// client as a tool-call update on the parent call, titled with the child
/// role. This drives the serve loop select, so it covers the live path a unit
/// test of the translator cannot.
#[tokio::test]
async fn test_child_status_live_card() {
    let session = SessionId::new();
    let (runner, entered, release) = blocking_runner();
    let bus: Arc<AgentBus> = Arc::new(Default::default());
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let server = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session)
        .with_bus(Some(bus.clone()));
    let (client_tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut client_rx) = mpsc::channel::<String>(256);
    let io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { server.serve(io).await });

    // The model's first step is a call to acp_blocking, whose id is toolu_1.
    send(&client_tx, &prompt_request(session, 11)).await;
    timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("the tool is running");

    let child = ChildDescriptor::new("child-1", "explore", ChildRunMode::Foreground)
        .with_description("find the cache")
        .with_parent_call("toolu_1");
    MessageBus::publish(
        bus.as_ref(),
        global_progress_topic(),
        BusMessage::Progress {
            child,
            turn: 2,
            tokens: 40,
            tool_uses: 1,
            last_activity: Some("reading file".into()),
        },
    );

    // Read frames until the parent-call update shows up on the child title.
    let mut seen = String::new();
    for _ in 0..40 {
        let frame = timeout(Duration::from_secs(2), recv(&mut client_rx))
            .await
            .expect("a frame arrives");
        let Ok(msg) = serde_json::from_str::<Value>(&frame) else {
            continue;
        };
        if msg.get("method") == Some(&json!("session/update")) {
            let update = &msg["params"]["update"];
            if update["sessionUpdate"] == json!("tool_call_update")
                && update["toolCallId"] == json!("toolu_1")
            {
                seen = update.to_string();
                break;
            }
        }
    }
    assert!(
        seen.contains("Agent (explore): find the cache"),
        "the parent card shows the child role: {seen}"
    );
    assert!(seen.contains("in_progress"), "{seen}");

    release.send(()).ok();
    drop(client_tx);
    drop(handle.await);
}
