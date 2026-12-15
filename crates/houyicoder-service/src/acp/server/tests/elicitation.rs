//! End-to-end tests for the elicitation form bridge. A question tool asks
//! through elicitation/create when the client declared the form capability,
//! and falls back to a permission card when it did not.

use super::*;
use houyicoder_core::agent::AskUserQuestionTool;
use houyicoder_protocol::acp_wire::ELICITATION_CREATE;
use houyicoder_protocol::llm::InputItem;

fn question_input() -> Value {
    json!({
        "questions": [{
            "question": "Which database?",
            "header": "Storage",
            "options": [
                {"label": "sqlite", "description": "a single file"},
                {"label": "postgres", "description": "a server"}
            ],
            "multiSelect": false
        }]
    })
}

/// The transcript each model call carried. The resumed turn is the proof the
/// answer reached the model: its tool result holds the answers map.
#[derive(Default)]
struct SeenInputs {
    turns: Mutex<Vec<Vec<InputItem>>>,
}

/// Records every request before delegating to the scripted replies.
struct CapturingProvider {
    inner: FakeProvider,
    seen: Arc<SeenInputs>,
}

impl ModelProvider for CapturingProvider {
    fn complete(
        &self,
        request: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.seen
            .turns
            .lock()
            .expect("record request")
            .push(request.input.clone());
        self.inner.complete(request)
    }

    fn stream(&self, request: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.seen
            .turns
            .lock()
            .expect("record request")
            .push(request.input.clone());
        self.inner.stream(request)
    }

    fn capabilities(&self) -> ModelCapabilities {
        self.inner.capabilities()
    }
}

fn questioning_runner() -> (Arc<Runner>, Arc<SeenInputs>) {
    let seen = Arc::new(SeenInputs::default());
    let provider = CapturingProvider {
        inner: FakeProvider::new(vec![
            tool_call_with_input("toolu_q", "AskUserQuestion", question_input()),
            text_response("answered"),
        ]),
        seen: Arc::clone(&seen),
    };
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(AskUserQuestionTool::new()));
    (runner_with(provider, tools), seen)
}

/// A served session plus the client end of its pipe and the recorded model
/// requests.
struct Harness {
    handle: JoinHandle<Result<(), ProtocolError>>,
    client: mpsc::Sender<String>,
    frames: mpsc::Receiver<String>,
    seen: Arc<SeenInputs>,
    inspector: Arc<Runner>,
}

fn spawn(forms: bool, session: SessionId) -> Harness {
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let (runner, seen) = questioning_runner();
    let inspector = Arc::clone(&runner);
    let srv = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session)
        .with_client_elicitation(forms);
    let (client, server_rx) = mpsc::channel::<String>(256);
    let (server_tx, frames) = mpsc::channel::<String>(256);
    let mut io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { srv.serve(&mut io).await });
    Harness {
        handle,
        client,
        frames,
        seen,
        inspector,
    }
}

#[tokio::test]
async fn test_question_uses_form() {
    let session = SessionId::new();
    let mut harness = spawn(true, session);
    send(&harness.client, &prompt_request(session, 1)).await;

    let ask = recv_fs_request(&mut harness.frames, ELICITATION_CREATE).await;
    let params = ask.params.as_ref().expect("form params");
    assert_eq!(params["mode"], "form");
    assert_eq!(params["sessionId"], session.to_string());
    let field = &params["requestedSchema"]["properties"]["Which database?"];
    assert_eq!(field["type"], "string");
    assert_eq!(field["title"], "Storage");
    assert_eq!(field["oneOf"][0]["const"], "sqlite");
    assert_eq!(params["requestedSchema"]["required"][0], "Which database?");

    let reply = AcpResponse::ok(
        ask.id.clone(),
        json!({
            "action": "accept",
            "content": {"Which database?": "sqlite"}
        }),
    );
    send(&harness.client, &reply).await;

    let result = recv_prompt_result(&mut harness.frames, 1).await;
    assert_eq!(result["stopReason"], "end_turn");
    drop(harness.client);
    harness.handle.await.expect("join").expect("clean close");

    let turns = harness.seen.turns.lock().expect("recorded turns");
    assert_eq!(turns.len(), 2, "the answer resumed the turn");
    let answers = turns[1].iter().find_map(|item| match item {
        InputItem::ToolResult { output, .. } => output.get("answers").cloned(),
        _ => None,
    });
    let answers = answers.expect("the answer rode back as the tool result");
    assert_eq!(answers["Which database?"], "sqlite");
}

#[tokio::test]
async fn test_form_fallback_without_capability() {
    let session = SessionId::new();
    let mut harness = spawn(false, session);
    send(&harness.client, &prompt_request(session, 1)).await;

    let ask = recv_ask(&mut harness.frames).await;
    send(&harness.client, &allow_once(ask.id.clone())).await;

    let result = recv_prompt_result(&mut harness.frames, 1).await;
    assert_eq!(result["stopReason"], "end_turn");
    drop(harness.client);
    harness.handle.await.expect("join").expect("clean close");
    assert_eq!(harness.seen.turns.lock().expect("recorded turns").len(), 2);
}

/// A client that declared the form capability but rejects one request falls
/// back to the permission card, and the question stays on the trail once.
#[tokio::test]
async fn test_form_error_uses_card() {
    let session = SessionId::new();
    let mut harness = spawn(true, session);
    send(&harness.client, &prompt_request(session, 1)).await;

    let form = recv_fs_request(&mut harness.frames, ELICITATION_CREATE).await;
    send(
        &harness.client,
        &AcpResponse::err(form.id.clone(), AcpErrorCode::InternalError, "no form here"),
    )
    .await;

    let ask = recv_ask(&mut harness.frames).await;
    send(&harness.client, &allow_once(ask.id.clone())).await;

    let result = recv_prompt_result(&mut harness.frames, 1).await;
    assert_eq!(result["stopReason"], "end_turn");
    drop(harness.client);
    harness.handle.await.expect("join").expect("clean close");
    assert_eq!(harness.seen.turns.lock().expect("recorded turns").len(), 2);

    let events = harness.inspector.store().trajectory_tail(session);
    let asked = events
        .iter()
        .filter(|event| matches!(event.event, SessionEvent::PermissionAsked { .. }))
        .count();
    assert_eq!(asked, 1, "the question is on the trail once");
}
