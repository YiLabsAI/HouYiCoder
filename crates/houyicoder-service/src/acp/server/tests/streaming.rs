//! Live turn streaming: delta forwarding, progress throttling, user notices,
//! and the durable copy that covers a lossy or lagged stream.

use super::*;

/// A provider that streams text deltas with a small sleep between them, so
/// the run future is pending between deltas and the serve loop's live-delta
/// branch polls. A synchronous stream resolves in one poll and starves the
/// branch; the delay is what makes the live path observable.
struct StreamingProvider {
    text: String,
}

impl ModelProvider for StreamingProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        let text = self.text.clone();
        Box::pin(async move {
            Ok(CompletionResponse {
                output: vec![OutputItem::Text { text }],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            })
        })
    }
    fn stream(&self, _req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        let id = "t1".to_string();
        let parts: Vec<String> = vec!["hel".into(), "lo".into()];
        Box::pin(stream::unfold(
            (0u32, id, parts),
            |(i, id, parts)| async move {
                match i {
                    0 => Some((Ok(LlmEvent::StepStart { index: 0 }), (1, id, parts))),
                    1 => Some((Ok(LlmEvent::TextStart { id: id.clone() }), (2, id, parts))),
                    2 => {
                        sleep(Duration::from_millis(2)).await;
                        Some((
                            Ok(LlmEvent::TextDelta {
                                id: id.clone(),
                                text: parts[0].clone(),
                            }),
                            (3, id, parts),
                        ))
                    }
                    3 => {
                        sleep(Duration::from_millis(2)).await;
                        Some((
                            Ok(LlmEvent::TextDelta {
                                id: id.clone(),
                                text: parts[1].clone(),
                            }),
                            (4, id, parts),
                        ))
                    }
                    4 => Some((Ok(LlmEvent::TextEnd { id: id.clone() }), (5, id, parts))),
                    5 => Some((
                        Ok(LlmEvent::StepFinish {
                            index: 0,
                            reason: "stop".into(),
                            usage: None,
                        }),
                        (6, id, parts),
                    )),
                    _ => None,
                }
            },
        ))
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

/// A live-streamed turn forwards response deltas as session/update chunks
/// during the run and suppresses the durable copy, so the client sees the
/// deltas, not the delta plus the assembled message.
#[tokio::test]
async fn test_live_stream_sends_deltas() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider: Arc<dyn ModelProvider> = Arc::new(StreamingProvider {
        text: "hello".into(),
    });
    let mut runner = Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    let events = TurnEvents::new();
    events.install_on(&mut runner);
    let live = events.subscribe();
    let runner = Arc::new(runner);
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let server = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session)
        .with_events(live);
    let (tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut rx) = mpsc::channel::<String>(256);
    let io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { server.serve(io).await });

    send(&tx, &prompt_request(session, 1)).await;
    let mut chunk_lines: Vec<String> = Vec::new();
    let mut reply = None;
    for _ in 0..64 {
        let line = recv(&mut rx).await;
        if line.contains(r#""id":1"#) {
            reply = Some(line);
            break;
        }
        if line.contains("agent_message_chunk") {
            chunk_lines.push(line);
        }
    }
    let reply = reply.expect("got a prompt reply");
    assert!(reply.contains(r#""stopReason":"end_turn""#), "{reply}");
    // Both live deltas reach the client, including the tail that arrives in
    // the run's final frame; the durable full message is suppressed, so no
    // chunk carries the assembled text. This separates the live path from a
    // durable-only false green and proves the tail-drain fix.
    assert!(
        chunk_lines.iter().any(|l| l.contains(r#""text":"hel""#)),
        "the first live partial reached the client: {chunk_lines:?}"
    );
    assert!(
        chunk_lines.iter().any(|l| l.contains(r#""text":"lo""#)),
        "the tail live partial reached the client: {chunk_lines:?}"
    );
    assert!(
        !chunk_lines.iter().any(|l| l.contains(r#""text":"hello""#)),
        "the durable full message was suppressed: {chunk_lines:?}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A tool progress snapshot reaches the client as an update on the running
/// call while the turn is live.
#[tokio::test]
async fn test_progress_reaches_client() {
    let session = SessionId::new();
    let events = TurnEvents::new();
    let (runner, entered, release) = blocking_runner_live(&events);
    let publisher = events.clone();
    let stream = events.subscribe();
    let (handle, tx, mut rx) = spawn_server_events(runner, session, Some(stream), None);

    send(&tx, &prompt_request(session, 1)).await;
    entered.notified().await;
    publisher.publish(TurnStreamEvent::ToolProgress(
        ToolExecutionEvent::Progress {
            call_id: "toolu_1".into(),
            elapsed_secs: 2,
            timeout_secs: Some(60),
            tail: vec!["partial output".into()],
        },
    ));

    let line = loop {
        let line = recv(&mut rx).await;
        if line.contains("tool_call_update") {
            break line;
        }
    };
    assert!(line.contains(r#""status":"in_progress""#), "{line}");
    assert!(line.contains("partial output"), "{line}");

    let _ = release.send(());
    recv_prompt_result(&mut rx, 1).await;
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A burst of progress snapshots inside one pacing window becomes a single
/// update, so a fast-reporting tool cannot fill the client stream.
#[tokio::test]
async fn test_progress_burst_throttled() {
    let session = SessionId::new();
    let events = TurnEvents::new();
    let (runner, entered, release) = blocking_runner_live(&events);
    let publisher = events.clone();
    let stream = events.subscribe();
    let (handle, tx, mut rx) = spawn_server_events(
        runner,
        session,
        Some(stream),
        Some(Duration::from_secs(3600)),
    );

    send(&tx, &prompt_request(session, 1)).await;
    entered.notified().await;
    for _ in 0..3 {
        publisher.publish(TurnStreamEvent::ToolProgress(
            ToolExecutionEvent::Progress {
                call_id: "toolu_1".into(),
                elapsed_secs: 1,
                timeout_secs: None,
                tail: vec!["tick".into()],
            },
        ));
    }
    // The first snapshot must reach the client while the call still runs, so
    // wait for it before releasing the tool.
    let first = loop {
        let line = recv(&mut rx).await;
        if line.contains("tool_call_update") {
            break line;
        }
    };
    assert!(first.contains("in_progress"), "{first}");
    let _ = release.send(());

    let mut updates = 0;
    loop {
        let line = recv(&mut rx).await;
        if line.contains("tool_call_update") && line.contains("in_progress") {
            updates += 1;
        }
        if let Ok(AcpResponse::Result {
            id: AcpRequestId::Number(1),
            ..
        }) = serde_json::from_str::<AcpResponse>(&line)
        {
            break;
        }
    }
    assert_eq!(updates, 0, "no further update inside the pacing window");
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A user notice reaches the client as conversation text while the turn is
/// live.
#[tokio::test]
async fn test_notice_reaches_client() {
    let session = SessionId::new();
    let events = TurnEvents::new();
    let (runner, entered, release) = blocking_runner_live(&events);
    let publisher = events.clone();
    let stream = events.subscribe();
    let (handle, tx, mut rx) = spawn_server_events(runner, session, Some(stream), None);

    send(&tx, &prompt_request(session, 1)).await;
    entered.notified().await;
    publisher.publish(TurnStreamEvent::Notice(UserNoticeEvent {
        message: "sandbox widened".into(),
    }));

    let line = loop {
        let line = recv(&mut rx).await;
        if line.contains("sandbox widened") {
            break line;
        }
    };
    assert!(line.contains("agent_message_chunk"), "{line}");

    let _ = release.send(());
    recv_prompt_result(&mut rx, 1).await;
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A turn whose live stream dropped events keeps its durable copy, so the
/// client still receives the whole message after losing some deltas.
#[test]
fn test_lossy_turn_keeps_durable() {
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
    let message = SessionEvent::AssistantMessage {
        text: "hello".into(),
        thinking: None,
    };
    server.streamed_text.store(true, Ordering::Relaxed);
    assert!(
        server.suppresses_durable(&message),
        "a fully streamed turn suppresses the duplicate"
    );
    server.stream_lossy = true;
    assert!(
        !server.suppresses_durable(&message),
        "a lossy turn keeps the durable copy"
    );
}

/// A progress snapshot for a call whose durable result was already pushed is
/// dropped, so a completed card never goes back to running.
#[tokio::test]
async fn test_progress_after_result_dropped() {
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
    let result = SessionLogEntry {
        id: EventId::new(),
        session,
        ts: 0,
        prev_hash: None,
        event: SessionEvent::ToolResult {
            call_id: "toolu_1".into(),
            output: json!({"ok": true}),
            duration_ms: 1,
            started_at_ms: None,
            diff: None,
        },
    };
    server
        .push_durable_event(&mut io, &result)
        .await
        .expect("durable result pushed");
    let completed = client_rx.recv().await.expect("completed update");
    assert!(completed.contains("completed"), "{completed}");

    server
        .push_progress(
            &mut io,
            &ToolExecutionEvent::Progress {
                call_id: "toolu_1".into(),
                elapsed_secs: 1,
                timeout_secs: None,
                tail: vec!["tick".into()],
            },
        )
        .await
        .expect("push completes");
    assert!(
        client_rx.try_recv().is_err(),
        "no update follows the completed status"
    );
}

/// A multi-step turn that fell behind delivers the first step's durable
/// message while the turn is still running, not only at its end, so the
/// in-loop lag note is load-bearing and not just the tail drain.
#[tokio::test]
async fn test_lag_keeps_first_step() {
    let session = SessionId::new();
    let (tool, entered, release) = blocking_latch();
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(tool));
    let provider: Arc<dyn ModelProvider> = Arc::new(FakeProvider::new(vec![
        CompletionResponse {
            output: vec![
                OutputItem::Text {
                    text: "step one".into(),
                },
                OutputItem::ToolCall {
                    id: "toolu_1".into(),
                    name: "acp_blocking".into(),
                    input: json!({}),
                },
            ],
            usage: Usage::default(),
            model: "test".into(),
            finish_reason: None,
        },
        text_response("second"),
    ]));
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let mut runner = Runner::new(
        store,
        provider,
        tools,
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    let events = TurnEvents::new();
    events.install_on(&mut runner);
    let stream = events.subscribe();
    for _ in 0..600 {
        events.publish(TurnStreamEvent::Response(
            ResponseStreamEvent::AssistantTextDelta { text: "x".into() },
        ));
    }
    let (handle, tx, mut rx) = spawn_server_events(Arc::new(runner), session, Some(stream), None);

    send(&tx, &prompt_request(session, 1)).await;
    entered.notified().await;
    // The tool holds the turn open, so this proof must come from the run's
    // own drain rather than its tail.
    let mut saw_first_step = false;
    for _ in 0..1024 {
        let line = recv(&mut rx).await;
        if line.contains("agent_message_chunk") && line.contains("step one") {
            saw_first_step = true;
            break;
        }
    }
    assert!(
        saw_first_step,
        "the first step's durable text arrives before the turn ends"
    );

    let _ = release.send(());
    recv_prompt_result(&mut rx, 1).await;
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A turn whose live stream fell behind still delivers the durable copy of
/// the reply, so a client that lost deltas receives the whole text.
#[tokio::test]
async fn test_lagged_stream_keeps_durable() {
    let session = SessionId::new();
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider: Arc<dyn ModelProvider> = Arc::new(StreamingProvider {
        text: "hello".into(),
    });
    let mut runner = Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            model: "test".into(),
            instructions: "test".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    );
    let events = TurnEvents::new();
    events.install_on(&mut runner);
    let stream = events.subscribe();
    // More events than the stream holds, published before the turn reads
    // any, so the first read of the turn is a lag.
    for _ in 0..600 {
        events.publish(TurnStreamEvent::Response(
            ResponseStreamEvent::AssistantTextDelta { text: "x".into() },
        ));
    }
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let server = AcpServer::new(
        adapter,
        Arc::new(runner),
        Arc::new(DefaultModeGate::new()),
        session,
    )
    .with_events(stream);
    let (tx, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, mut rx) = mpsc::channel::<String>(256);
    let io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { server.serve(io).await });

    send(&tx, &prompt_request(session, 1)).await;
    let mut chunks: Vec<String> = Vec::new();
    loop {
        let line = recv(&mut rx).await;
        if line.contains(r#""id":1"#) {
            break;
        }
        if line.contains("agent_message_chunk") {
            chunks.push(line);
        }
    }
    assert!(
        chunks.iter().any(|line| line.contains(r#""text":"hello""#)),
        "the durable reply arrives after the lag: {chunks:?}"
    );

    drop(tx);
    handle.await.expect("join").expect("clean close");
}
