use super::*;
use futures::StreamExt;
use houyicoder_protocol::cache_policy::PromptCacheFormat;
use houyicoder_protocol::llm::{CompletionRequest, InputItem, ModelSettings, ToolDef};

#[test]
fn test_fake_returns_canned_text() {
    let p = FakeProvider::text("hello");
    let req = CompletionRequest {
        model: "test".into(),
        instructions: "you are a test".into(),
        dynamic_boundary: None,
        input: vec![InputItem::User {
            content: "hi".into(),
        }],
        tools: vec![],
        settings: ModelSettings::default(),
        cache_breakpoints: Vec::new(),
        cache_format: PromptCacheFormat::AutoPrefix,
    };
    let resp = pollster::block_on(p.complete(req)).expect("fake completes");
    assert_eq!(resp.output.len(), 1);
    assert!(matches!(resp.output[0], OutputItem::Text { ref text } if text == "hello"));
    assert!(!resp.has_tool_calls());
}

#[test]
fn test_has_tool_calls_detects() {
    let resp = CompletionResponse {
        output: vec![
            OutputItem::Text {
                text: "calling".into(),
            },
            OutputItem::ToolCall {
                id: "c1".into(),
                name: "edit".into(),
                input: serde_json::json!({}),
            },
        ],
        usage: Usage::default(),
        model: "test".into(),
        finish_reason: None,
    };
    assert!(resp.has_tool_calls());
}

#[test]
fn test_model_provider_is_object() {
    let _boxed: Box<dyn ModelProvider> = Box::new(FakeProvider::text("x"));
}

#[test]
fn test_request_response_serde_round() {
    let req = CompletionRequest {
        model: "m".into(),
        instructions: "sys".into(),
        dynamic_boundary: None,
        input: vec![InputItem::User {
            content: "hi".into(),
        }],
        tools: vec![ToolDef {
            name: "edit".into(),
            description: "edit a file".into(),
            input_schema: serde_json::json!({"type": "object"}),
        }],
        settings: ModelSettings {
            temperature: Some(0.0),
            ..Default::default()
        },
        cache_breakpoints: Vec::new(),
        cache_format: PromptCacheFormat::AutoPrefix,
    };
    let json = serde_json::to_string(&req).unwrap();
    let back: CompletionRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(back, req);
}

#[test]
fn test_provider_error_retryable() {
    assert!(ProviderError::Network.retryable());
    assert!(
        ProviderError::RateLimit {
            retry_after_ms: None
        }
        .retryable()
    );
    assert!(ProviderError::ProviderInternal.retryable());
    assert!(!ProviderError::Auth.retryable());
    assert!(!ProviderError::InvalidRequest("x".into()).retryable());
    assert!(!ProviderError::StreamProtocol("bad".into()).retryable());
}

fn stub_req() -> CompletionRequest {
    CompletionRequest {
        model: "test".into(),
        instructions: String::new(),
        dynamic_boundary: None,
        input: vec![InputItem::User {
            content: "hi".into(),
        }],
        tools: vec![],
        settings: ModelSettings::default(),
        cache_breakpoints: Vec::new(),
        cache_format: PromptCacheFormat::AutoPrefix,
    }
}

#[test]
fn test_fake_cycles_repeats_last() {
    // Two responses: first carries a tool call, second plain text. The
    // third call (past the list) must repeat the last, so a run that loops
    // past the sequence ends on the text response instead of re-emitting the
    // tool call forever.
    let p = FakeProvider::from_outputs(vec![
        vec![OutputItem::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            input: serde_json::json!({"path": "a"}),
        }],
        vec![OutputItem::Text {
            text: "done".into(),
        }],
    ]);
    let r1 = pollster::block_on(p.complete(stub_req())).expect("call 1");
    assert!(r1.has_tool_calls());
    let r2 = pollster::block_on(p.complete(stub_req())).expect("call 2");
    assert!(!r2.has_tool_calls());
    let r3 = pollster::block_on(p.complete(stub_req())).expect("call 3");
    assert!(
        !r3.has_tool_calls(),
        "call past the list must repeat the last (text) response"
    );
}

#[test]
fn test_fake_stream_tool_call() {
    // The stream path delegates to stream_from_response, so a ToolCall
    // response surfaces a ToolCall event (the runner executes the tool).
    let p = FakeProvider::from_outputs(vec![vec![OutputItem::ToolCall {
        id: "c1".into(),
        name: "glob".into(),
        input: serde_json::json!({"pattern": "*.rs"}),
    }]]);
    let stream = p.stream(stub_req());
    let events: Vec<_> = pollster::block_on(async {
        let mut s = stream;
        let mut out = Vec::new();
        while let Some(ev) = s.next().await {
            out.push(ev);
        }
        out
    });
    assert!(
        events.iter().any(|e| matches!(
            e,
            Ok(LlmEvent::ToolCall { name, .. }) if name == "glob"
        )),
        "stream must emit the ToolCall event: {events:?}"
    );
}

/// with_error returns the injected ProviderError on every complete() call.
#[test]
fn test_with_error_propagates() {
    let p = FakeProvider::with_error(ProviderError::Auth);
    let req = CompletionRequest {
        model: "test".into(),
        instructions: "".into(),
        dynamic_boundary: None,
        input: vec![],
        tools: vec![],
        settings: ModelSettings::default(),
        cache_breakpoints: Vec::new(),
        cache_format: PromptCacheFormat::AutoPrefix,
    };
    let err = pollster::block_on(p.complete(req)).unwrap_err();
    assert!(matches!(err, ProviderError::Auth), "injected Auth returned");

    let p2 = FakeProvider::with_error(ProviderError::ModelNotFound("x".into()));
    let err2 = pollster::block_on(p2.complete(CompletionRequest {
        model: "test".into(),
        instructions: "".into(),
        dynamic_boundary: None,
        input: vec![],
        tools: vec![],
        settings: ModelSettings::default(),
        cache_breakpoints: Vec::new(),
        cache_format: PromptCacheFormat::AutoPrefix,
    }))
    .unwrap_err();
    assert!(
        matches!(err2, ProviderError::ModelNotFound(_)),
        "injected ModelNotFound returned"
    );
}

/// ModelNotFound Display names the model id and says the provider has no such
/// model. The sentence is the user-facing text, so it carries the meaning
/// directly instead of stacking a not-found prefix in front of the id.
#[test]
fn test_model_not_found_display() {
    let e = ProviderError::ModelNotFound("qwen3.8-max".into());
    let s = e.to_string();
    assert!(s.contains("qwen3.8-max"), "id in display: {s}");
    assert!(s.contains("no model named"), "absence in display: {s}");
}

/// A routed script answers a request by a marker in its user messages, so a parent
/// and a child sharing one provider each get their own replies whichever calls
/// first; unrouted entries keep the shared order.
#[test]
fn test_script_routes_by_marker() {
    let script: Vec<ScriptEntry> = serde_json::from_str(
        r#"[
            [{"type":"Text","text":"parent one"}],
            {"user_contains":"child task","output":[{"type":"Text","text":"child reply"}]},
            [{"type":"Text","text":"parent two"}]
        ]"#,
    )
    .expect("script parses");
    let p = FakeProvider::from_script(script);
    let ask = |text: &str| {
        let mut req = stub_req();
        req.input = vec![
            InputItem::User {
                content: text.into(),
            },
            InputItem::User {
                content: "a later message".into(),
            },
        ];
        let resp = pollster::block_on(p.complete(req)).expect("fake completes");
        match &resp.output[0] {
            OutputItem::Text { text } => text.clone(),
            other => panic!("unexpected {other:?}"),
        }
    };
    assert_eq!(ask("run the child task now"), "child reply");
    assert_eq!(ask("find auth"), "parent one");
    assert_eq!(ask("find auth"), "parent two");
    assert_eq!(ask("child task again"), "child reply");
}
