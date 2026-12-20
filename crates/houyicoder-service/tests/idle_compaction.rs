//! Warm-prefix compaction scheduled between turns.
//!
//! The first turn ends above the economy threshold and leaves the provider
//! cache warm. The server compacts in the background while the input box is
//! free. The next message waits for that task without starting a second
//! summary, and a reset cancels it before any boundary is recorded.

mod common;

use std::future::pending;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::{pair, recv_frame_within, recv_hello, send_frame};
use futures::channel::mpsc;
use houyicoder_api::provider::{ModelProvider, stream_from_response};
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::{PFut, PStream};
use houyicoder_context::{EventId, SessionEvent, SessionId, SessionLogEntry};
use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{LlmSummarizer, Runner, ToolRegistry};
use houyicoder_memory::InMemoryBackend;
use houyicoder_permission::DefaultModeGate;
use houyicoder_protocol::envelope::{
    ClientFrame, RequestEnvelope, RequestId, ResponsePayload, ServerFrame,
};
use houyicoder_protocol::extension::ToolError;
use houyicoder_protocol::frontend::run::ContentBlock;
use houyicoder_protocol::frontend::{FrontendRequest, SessionId as FrontendSessionId};
use houyicoder_protocol::handshake::Hello;
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, LlmEvent, ModelCapabilities, OutputItem, ProviderError,
    Usage, UsageProvenance,
};
use houyicoder_service::server::Server;
use houyicoder_session::SessionStore;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Duration, timeout};

const FRAME_TIMEOUT: Duration = Duration::from_secs(5);

struct RecordingProvider {
    stream_requests: Mutex<Vec<CompletionRequest>>,
    complete_requests: Mutex<Vec<CompletionRequest>>,
    stream_calls: Mutex<Vec<CompletionResponse>>,
    summary_started: Notify,
    summary_blocked: AtomicBool,
    summary_gate: Option<Arc<Notify>>,
}

impl RecordingProvider {
    fn new(summary_blocked: bool) -> Self {
        Self {
            stream_requests: Mutex::new(Vec::new()),
            complete_requests: Mutex::new(Vec::new()),
            stream_calls: Mutex::new(vec![
                turn_response("first reply"),
                turn_response("second reply"),
            ]),
            summary_started: Notify::new(),
            summary_blocked: AtomicBool::new(summary_blocked),
            summary_gate: None,
        }
    }

    fn gated(gate: Arc<Notify>) -> Self {
        let mut provider = Self::new(false);
        provider.summary_gate = Some(gate);
        provider
    }

    fn stream_requests(&self) -> Vec<CompletionRequest> {
        self.stream_requests.lock().unwrap().clone()
    }

    fn complete_requests(&self) -> Vec<CompletionRequest> {
        self.complete_requests.lock().unwrap().clone()
    }
}

fn turn_response(text: &str) -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text { text: text.into() }],
        usage: Usage {
            input_tokens: 130_000,
            output_tokens: 100,
            total_tokens: 130_100,
            non_cached_input_tokens: 1_000,
            cache_read_input_tokens: 129_000,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            provenance: UsageProvenance::ALL_REPORTED,
        },
        model: "test".into(),
        finish_reason: None,
    }
}

fn summary_response() -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: "IDLE-SUMMARY".into(),
        }],
        usage: Usage {
            input_tokens: 120_000,
            output_tokens: 100,
            total_tokens: 120_100,
            non_cached_input_tokens: 2_000,
            cache_read_input_tokens: 118_000,
            cache_write_input_tokens: 0,
            reasoning_tokens: 0,
            provenance: UsageProvenance::ALL_REPORTED,
        },
        model: "test".into(),
        finish_reason: None,
    }
}

impl ModelProvider for RecordingProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.complete_requests.lock().unwrap().push(req);
        self.summary_started.notify_waiters();
        let blocked = self.summary_blocked.load(Ordering::Relaxed);
        let gate = self.summary_gate.clone();
        Box::pin(async move {
            if blocked {
                pending::<()>().await;
            }
            if let Some(gate) = gate {
                gate.notified().await;
            }
            Ok(summary_response())
        })
    }

    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.stream_requests.lock().unwrap().push(req);
        let response = self.stream_calls.lock().unwrap().remove(0);
        stream_from_response(response)
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

async fn seed_history(runner: &Runner, session: SessionId) {
    let store = runner.store();
    for turn in 0..5 {
        store
            .append(SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: SessionEvent::UserInput {
                    text: format!("earlier request {turn}"),
                },
            })
            .await
            .unwrap();
        store
            .append(SessionLogEntry {
                id: EventId::new(),
                session,
                ts: 0,
                prev_hash: None,
                event: SessionEvent::AssistantMessage {
                    text: format!("earlier reply {turn}"),
                    thinking: None,
                },
            })
            .await
            .unwrap();
    }
}

fn runner_with(provider: Arc<RecordingProvider>) -> Arc<Runner> {
    runner_with_tools(provider, ToolRegistry::new())
}

/// A shell tool that answers the typed command without spawning a process.
struct EchoShell;

impl Tool for EchoShell {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> &str {
        "answers the direct shell command"
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn execute(
        &self,
        _ctx: ToolCtx,
        input: serde_json::Value,
    ) -> PFut<'_, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            let command = input.get("command").and_then(|v| v.as_str()).unwrap_or("");
            Ok(serde_json::json!({"stdout": format!("ran {command}"), "success": true}))
        })
    }
}

fn runner_with_shell(provider: Arc<RecordingProvider>) -> Arc<Runner> {
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(EchoShell));
    runner_with_tools(provider, tools)
}

fn runner_with_notify(
    provider: Arc<RecordingProvider>,
    tools: ToolRegistry,
    append_notify: Option<Arc<Notify>>,
) -> Arc<Runner> {
    let provider: Arc<dyn ModelProvider> = provider;
    let summarizer = Arc::new(LlmSummarizer::new(provider.clone(), "test".into()));
    let mut store = SessionStore::new(Box::new(InMemoryBackend::new()));
    if let Some(notify) = append_notify {
        store = store.with_append_notify(notify);
    }
    let runner = Runner::new(
        Arc::new(store),
        provider,
        tools,
        RunnerConfig {
            model: "test".into(),
            ..RunnerConfig::default()
        },
    )
    .with_summarizer(summarizer);
    Arc::new(runner)
}

fn runner_with_tools(provider: Arc<RecordingProvider>, tools: ToolRegistry) -> Arc<Runner> {
    runner_with_notify(provider, tools, None)
}

async fn wait_for_summary(provider: &RecordingProvider) {
    timeout(FRAME_TIMEOUT, async {
        loop {
            let notified = provider.summary_started.notified();
            if !provider.complete_requests().is_empty() {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect("the idle compaction never started its shared summary");
}

async fn wait_for_boundary(runner: &Runner, session: SessionId, append_notify: &Notify) {
    timeout(FRAME_TIMEOUT, async {
        loop {
            let notified = append_notify.notified();
            let events = runner.store().replay(session).await.unwrap();
            if events
                .iter()
                .any(|entry| matches!(entry.event, SessionEvent::CompactionBoundary { .. }))
            {
                return;
            }
            notified.await;
        }
    })
    .await
    .expect("the idle compaction never recorded a boundary");
}

async fn start_server(
    runner: Arc<Runner>,
    session: SessionId,
) -> (mpsc::Sender<String>, mpsc::Receiver<String>, JoinHandle<()>) {
    let (io, mut client_tx, mut client_rx) = pair();
    let server = Server::new(runner, session, Arc::new(DefaultModeGate::new()));
    let handle = tokio::spawn(async move {
        drop(server.serve(io).await);
    });
    send_frame(&mut client_tx, &Hello::local()).await;
    let _hello = recv_hello(&mut client_rx).await;
    (client_tx, client_rx, handle)
}

async fn send_message(tx: &mut mpsc::Sender<String>, session: SessionId, req_id: u64, text: &str) {
    send_frame(
        tx,
        &ClientFrame::Request(RequestEnvelope::new(
            RequestId(req_id),
            FrontendRequest::MessageSend {
                session_id: FrontendSessionId::new(session.to_string()),
                content: vec![ContentBlock::Text { text: text.into() }],
                disabled_skills: Default::default(),
            },
        )),
    )
    .await;
}

async fn recv_response(rx: &mut mpsc::Receiver<String>, req_id: u64) -> ResponsePayload {
    loop {
        let frame = recv_frame_within(rx, FRAME_TIMEOUT).await;
        if let ServerFrame::Response(response) = frame
            && response.req_id == RequestId(req_id)
        {
            return response.payload;
        }
    }
}

#[tokio::test]
async fn test_idle_compaction_prepares_turn() {
    let provider = Arc::new(RecordingProvider::new(false));
    let append_notify = Arc::new(Notify::new());
    let runner = runner_with_notify(
        Arc::clone(&provider),
        ToolRegistry::new(),
        Some(Arc::clone(&append_notify)),
    );
    let session = SessionId::new();
    seed_history(&runner, session).await;
    let (mut client_tx, mut client_rx, _server) = start_server(Arc::clone(&runner), session).await;
    send_message(&mut client_tx, session, 1, "first request").await;
    let first = recv_response(&mut client_rx, 1).await;
    assert!(matches!(first, ResponsePayload::RunOk(_)));

    wait_for_summary(&provider).await;
    let first_requests = provider.stream_requests();
    let summary_requests = provider.complete_requests();
    let turn_request = &first_requests[0];
    let summary_request = &summary_requests[0];
    assert!(
        !turn_request.input.is_empty(),
        "the first turn sent a model request"
    );
    assert_eq!(
        summary_request.input[0], turn_request.input[0],
        "the shared summary request keeps the warmed prefix"
    );
    wait_for_boundary(&runner, session, &append_notify).await;

    send_message(&mut client_tx, session, 2, "second request").await;
    let second = recv_response(&mut client_rx, 2).await;
    assert!(matches!(second, ResponsePayload::RunOk(_)));
    let after_second = provider.stream_requests();
    assert_eq!(
        after_second.len(),
        2,
        "the second turn sends one main request with no repeat summary"
    );
    assert_eq!(
        provider.complete_requests().len(),
        1,
        "a completed idle compaction is not repeated before the next turn"
    );
    let assembled = format!("{:?}", after_second[1].input);
    assert!(
        assembled.contains("IDLE-SUMMARY"),
        "the second turn reads the compacted view"
    );
}

#[tokio::test]
async fn test_turn_waits_for_compaction() {
    let gate = Arc::new(Notify::new());
    let provider = Arc::new(RecordingProvider::gated(Arc::clone(&gate)));
    let runner = runner_with(Arc::clone(&provider));
    let session = SessionId::new();
    seed_history(&runner, session).await;
    let (mut client_tx, mut client_rx, _server) = start_server(Arc::clone(&runner), session).await;
    send_message(&mut client_tx, session, 1, "first request").await;
    let first = recv_response(&mut client_rx, 1).await;
    assert!(matches!(first, ResponsePayload::RunOk(_)));
    wait_for_summary(&provider).await;

    send_message(&mut client_tx, session, 2, "second request").await;
    send_frame(
        &mut client_tx,
        &ClientFrame::Request(RequestEnvelope::new(RequestId(3), FrontendRequest::Status)),
    )
    .await;
    let status = recv_response(&mut client_rx, 3).await;
    assert!(
        matches!(status, ResponsePayload::Status(_)),
        "the server reads frames while waiting for idle compaction"
    );
    assert_eq!(
        provider.stream_requests().len(),
        1,
        "the next turn waits for the active compaction"
    );
    gate.notify_one();
    let second = recv_response(&mut client_rx, 2).await;
    assert!(matches!(second, ResponsePayload::RunOk(_)));
    let after_second = provider.stream_requests();
    assert_eq!(after_second.len(), 2);
    assert_eq!(provider.complete_requests().len(), 1);
    let assembled = format!("{:?}", after_second[1].input);
    assert!(
        assembled.contains("IDLE-SUMMARY"),
        "the waiting turn reads the compacted view"
    );
}

#[tokio::test]
async fn test_direct_shell_waits() {
    let gate = Arc::new(Notify::new());
    let provider = Arc::new(RecordingProvider::gated(Arc::clone(&gate)));
    let runner = runner_with_shell(Arc::clone(&provider));
    let session = SessionId::new();
    seed_history(&runner, session).await;
    let (mut client_tx, mut client_rx, _server) = start_server(Arc::clone(&runner), session).await;
    send_message(&mut client_tx, session, 1, "first request").await;
    let first = recv_response(&mut client_rx, 1).await;
    assert!(matches!(first, ResponsePayload::RunOk(_)));
    wait_for_summary(&provider).await;

    send_frame(
        &mut client_tx,
        &ClientFrame::Request(RequestEnvelope::new(
            RequestId(2),
            FrontendRequest::DirectShellRun {
                session_id: FrontendSessionId::new(session.to_string()),
                command: "echo direct".into(),
            },
        )),
    )
    .await;
    send_frame(
        &mut client_tx,
        &ClientFrame::Request(RequestEnvelope::new(RequestId(3), FrontendRequest::Status)),
    )
    .await;
    let mut early_shell = None;
    loop {
        let frame = recv_frame_within(&mut client_rx, FRAME_TIMEOUT).await;
        if let ServerFrame::Response(response) = frame {
            if response.req_id == RequestId(2) {
                early_shell = Some(response.payload);
            }
            if response.req_id == RequestId(3) {
                break;
            }
        }
    }
    assert!(
        early_shell.is_none(),
        "direct shell waits for idle compaction without a busy error: {early_shell:?}"
    );
    assert_eq!(provider.stream_requests().len(), 1);
    gate.notify_one();
    let shell = recv_response(&mut client_rx, 2).await;
    assert!(
        matches!(shell, ResponsePayload::Ack),
        "direct shell runs after compaction: {shell:?}"
    );
}

#[tokio::test]
async fn test_clear_cancels_idle_compaction() {
    let provider = Arc::new(RecordingProvider::new(true));
    let runner = runner_with(Arc::clone(&provider));
    let session = SessionId::new();
    seed_history(&runner, session).await;
    let (mut client_tx, mut client_rx, _server) = start_server(Arc::clone(&runner), session).await;
    send_message(&mut client_tx, session, 1, "first request").await;
    let first = recv_response(&mut client_rx, 1).await;
    assert!(matches!(first, ResponsePayload::RunOk(_)));
    wait_for_summary(&provider).await;

    send_frame(
        &mut client_tx,
        &ClientFrame::Request(RequestEnvelope::new(
            RequestId(2),
            FrontendRequest::SessionReset {
                session_id: FrontendSessionId::new(session.to_string()),
            },
        )),
    )
    .await;
    let reset = recv_response(&mut client_rx, 2).await;
    assert!(matches!(reset, ResponsePayload::Ack));

    let events = runner.store().replay(session).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|entry| matches!(entry.event, SessionEvent::CompactionBoundary { .. })),
        "a cancelled idle compaction leaves no boundary behind"
    );
    send_message(&mut client_tx, session, 3, "after clear").await;
    let next = recv_response(&mut client_rx, 3).await;
    assert!(
        matches!(next, ResponsePayload::RunOk(_)),
        "the next turn starts without a stale driving slot"
    );
}
