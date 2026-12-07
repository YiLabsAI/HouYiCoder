//! Tests for the provider port and response-to-stream adapter.

use std::future::poll_fn;

use super::*;

async fn collect_reasons(resp: CompletionResponse) -> (String, String) {
    let mut stream = stream_from_response(resp);
    let mut step_reason = String::new();
    let mut final_reason = String::new();
    while let Some(item) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        match item.expect("clean stream item") {
            LlmEvent::StepFinish { reason, .. } => step_reason = reason,
            LlmEvent::Finish { reason, .. } => final_reason = reason,
            _ => {}
        }
    }
    (step_reason, final_reason)
}

#[tokio::test]
async fn test_stream_forwards_finish_reason() {
    let truncated = CompletionResponse {
        output: vec![OutputItem::Text {
            text: "part".into(),
        }],
        finish_reason: Some("length".into()),
        ..Default::default()
    };
    assert_eq!(
        collect_reasons(truncated).await,
        ("length".to_string(), "length".to_string()),
        "an explicit finish reason reaches both terminal stream events"
    );

    let default_stop = CompletionResponse {
        output: vec![OutputItem::Text { text: "ok".into() }],
        finish_reason: None,
        ..Default::default()
    };
    assert_eq!(
        collect_reasons(default_stop).await,
        ("stop".to_string(), "stop".to_string()),
        "an omitted finish reason defaults to a natural stop"
    );
}
