//! What the model receives for a tool result the block store holds: the
//! evidence a command prints last stays visible in the served view, the
//! hint names a read that recovers the rest in one call, and a result small
//! enough to carry inline stays compact.

use std::env::temp_dir;
use std::fs::remove_dir_all;
use std::process::id;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::vec::IntoIter;

use houyicoder_api::provider::ModelProvider;
use houyicoder_api::provider::stream_from_response;
use houyicoder_api::tool::{Tool, ToolCtx};
use houyicoder_async::{PFut, PStream};
use houyicoder_context::{EventId, SessionId};
use houyicoder_memory::{InMemoryBackend, LocalFileBackend, SyncPolicy};
use houyicoder_protocol::llm::{
    CompletionRequest, CompletionResponse, InputItem, LlmEvent, ModelCapabilities, OutputItem,
    ProviderError, Usage,
};
use houyicoder_resilience::Retry;
use houyicoder_session::SessionStore;

use houyicoder_core::agent::runner_config::RunnerConfig;
use houyicoder_core::agent::{ConversationSearchTool, Runner, StubTool, ToolRegistry};

/// Answers from a script and records every request, so the test reads what
/// the model actually received.
struct ScriptedProvider {
    responses: Mutex<IntoIter<CompletionResponse>>,
    seen: Arc<Mutex<Vec<CompletionRequest>>>,
}

impl ScriptedProvider {
    fn new(responses: Vec<CompletionResponse>, seen: Arc<Mutex<Vec<CompletionRequest>>>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter()),
            seen,
        }
    }
}

impl ModelProvider for ScriptedProvider {
    fn complete(
        &self,
        req: CompletionRequest,
    ) -> PFut<'_, Result<CompletionResponse, ProviderError>> {
        self.seen.lock().expect("mutex").push(req);
        let next = self.responses.lock().expect("mutex").next();
        Box::pin(async move { Ok(next.expect("script has enough responses")) })
    }
    fn stream(&self, req: CompletionRequest) -> PStream<'_, Result<LlmEvent, ProviderError>> {
        self.seen.lock().expect("mutex").push(req);
        let next = self.responses.lock().expect("mutex").next();
        let next = next.expect("script has enough responses");
        stream_from_response(next)
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
}

fn text_response(text: &str) -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::Text {
            text: text.to_string(),
        }],
        usage: Usage::default(),
        model: "test".to_string(),
        finish_reason: None,
    }
}

fn tool_call_response(call_id: &str, name: &str, input: serde_json::Value) -> CompletionResponse {
    CompletionResponse {
        output: vec![OutputItem::ToolCall {
            id: call_id.to_string(),
            name: name.to_string(),
            input,
        }],
        usage: Usage::default(),
        model: "test".to_string(),
        finish_reason: None,
    }
}

fn config() -> RunnerConfig {
    RunnerConfig {
        model: "test".into(),
        instructions: "you are a test agent".into(),
        max_turns: 3,
        max_output_tokens: 8_000,
        retry: Retry {
            max_attempts: 2,
            ..Retry::default()
        },
    }
}

/// The form the assembly served for one call's result, as the request
/// carried it.
fn served_result(requests: &[CompletionRequest], call_id: &str) -> serde_json::Value {
    requests
        .iter()
        .rev()
        .find_map(|req| {
            req.input.iter().find_map(|item| match item {
                InputItem::ToolResult {
                    call_id: seen,
                    output,
                } if seen == call_id => Some(output.clone()),
                _ => None,
            })
        })
        .expect("the tool result reached the model")
}

/// Drive one tool call through a real runner and return every request the
/// model received; the later ones carry the tool result.
async fn run_tool_turn(
    store: Arc<SessionStore>,
    session: SessionId,
    call_id: &str,
    input: serde_json::Value,
) -> Vec<CompletionRequest> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(ScriptedProvider::new(
        vec![
            tool_call_response(call_id, "echo", input),
            text_response("done"),
        ],
        Arc::clone(&seen),
    ));
    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(StubTool::new("echo")));
    let runner = Runner::new(store, provider, tools, config());
    runner
        .run(session, "do the work".into())
        .await
        .expect("the run ends");
    seen.lock().expect("mutex").clone()
}

/// A result small enough to carry inline stays compact: no marker, no read
/// hint, and the content exactly as the tool produced it.
#[tokio::test]
async fn test_small_result_stays_inline() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let payload = "short output";
    let requests = run_tool_turn(store, SessionId::new(), "c1", serde_json::json!(payload)).await;
    let result = served_result(&requests, "c1");
    assert_eq!(
        result,
        serde_json::json!({"echo": payload}),
        "the small result passes through unchanged: {result}"
    );
}

/// The model's first view of an over-cap result keeps the failure the
/// command printed last: a build reports the error at the end, and the
/// model must learn the work failed without spending a read on it. This
/// depends on the preview's head-plus-tail split, so it lives beside that
/// fix rather than the hint change.
#[tokio::test]
async fn test_tail_error_reaches_model() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let mut payload = "compiling crate\n".repeat(2_500);
    payload.push_str("error[E0308]: mismatched types\n");
    let requests = run_tool_turn(store, SessionId::new(), "c1", serde_json::json!(payload)).await;
    let result = served_result(&requests, "c1");
    let carried = result.to_string();
    assert!(
        carried.contains("error[E0308]"),
        "the model's first view names the failure: {carried}"
    );
    assert!(
        carried.len() < 2_000,
        "the served form is a marker, not the payload: {} bytes",
        carried.len()
    );
}

#[tokio::test]
async fn test_hint_reads_beyond_preview() {
    let root = temp_dir().join(format!("result-recall-{}-{}", id(), EventId::new()));
    let store = Arc::new(SessionStore::new(Box::new(
        LocalFileBackend::new(root.clone()).with_sync_policy(SyncPolicy::None),
    )));
    let session = SessionId::new();

    // The payload is a tool output large enough that the isolate stage
    // externalizes it. The marker sits just past the preview's head so it
    // is unreachable from the request but inside the first read page; the
    // tail marker proves the stored content keeps everything the preview
    // dropped.
    let mid_needle = "MID_NEEDLE_m7";
    let tail_needle = "TAIL_NEEDLE_t9";
    let mut payload = String::new();
    for line in 0..6_000 {
        if line == 60 {
            payload.push_str(mid_needle);
            payload.push('\n');
        }
        payload.push_str("log line\n");
    }
    payload.push_str(tail_needle);

    let requests = run_tool_turn(
        Arc::clone(&store),
        session,
        "c1",
        serde_json::json!(payload),
    )
    .await;
    let result = served_result(&requests, "c1");

    // The request stays compact: the payload's middle is in the block store,
    // not in what the model carries, and the served form is a marker rather
    // than the content.
    let carried = result.to_string();
    assert!(
        !carried.contains(mid_needle),
        "the payload's middle is not re-sent: {carried}"
    );
    assert!(
        carried.len() < 2_000,
        "the served form is a marker, not the payload: {} bytes",
        carried.len()
    );

    // The served form carries the catalog id, and a read with that id
    // recovers the content beyond the preview without a listing step.
    let field = &result["echo"];
    let id = field
        .get("id")
        .and_then(|v| v.as_str())
        .expect("the served form names the catalog id");
    let hint = field
        .get("hint")
        .and_then(|v| v.as_str())
        .expect("the served form carries a hint");
    assert!(
        hint.contains(id),
        "the hint carries the id so the model can use it: {hint}"
    );

    let meter = Arc::new(AtomicU32::new(0));
    let search = ConversationSearchTool::new(store.clone(), Arc::clone(&meter));
    let ctx = ToolCtx::new("recall-1").with_session(session);
    let answer = search
        .execute(
            ctx,
            serde_json::json!({"results": {"op": "read", "id": id}}),
        )
        .await
        .expect("the read answers");
    let text = answer.to_string();
    assert!(
        text.contains(mid_needle),
        "the read returns content beyond the preview ({id}): {text}"
    );

    remove_dir_all(&root).ok();
}
