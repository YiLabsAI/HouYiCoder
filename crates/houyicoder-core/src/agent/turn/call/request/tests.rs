//! Tests for this module.

use std::sync::Arc;

use houyicoder_memory::InMemoryBackend;
use houyicoder_protocol::llm::InputItem;
use houyicoder_protocol::llm::ModelSettings;
use houyicoder_session::SessionStore;

use super::assemble_instructions;
use crate::agent::ContextMeasurement;
use crate::agent::Runner;
use crate::agent::ToolRegistry;
use crate::agent::context::AssembledContext;
use crate::agent::runner_config::RunnerConfig;
use crate::provider::test_support::FakeProvider;

/// The request bytes the model receives must not drift while measurement
/// changes: instructions, messages, and tools serialize to the same values.
#[test]
fn test_request_bytes_stable() {
    let store = Arc::new(SessionStore::new(Box::new(InMemoryBackend::new())));
    let provider = Arc::new(FakeProvider::text("done"));
    let runner = Runner::new(
        store,
        provider,
        ToolRegistry::new(),
        RunnerConfig {
            model: "test-model".into(),
            instructions: "extra rules".into(),
            ..RunnerConfig::default()
        },
    );
    let assembled = AssembledContext {
        system: "identity\n\nsystem".into(),
        dynamic_boundary: 8,
        messages: vec![InputItem::User {
            content: "hello".into(),
        }],
        measurement: ContextMeasurement::default(),
    };
    let request = runner.build_request("test-model", assembled, ModelSettings::default());
    assert_eq!(
        serde_json::to_string(&request.instructions).expect("instructions serialize"),
        r#""identity\n\nsystem\n\nextra rules""#
    );
    assert_eq!(
        serde_json::to_string(&request.input).expect("messages serialize"),
        r#"[{"role":"User","content":"hello"}]"#
    );
    assert_eq!(
        serde_json::to_string(&request.tools).expect("tools serialize"),
        "[]"
    );
    assert_eq!(request.model, "test-model");
}

#[test]
fn test_empty_configured_uses_assembled() {
    // Empty configured field returns the assembled system prompt unchanged.
    let assembled = "identity\n\nsystem";
    let out = assemble_instructions(assembled, "");
    assert_eq!(out, assembled);
}

#[test]
fn test_nonempty_configured_appends() {
    // A non-empty configured field appends to the assembled system prompt.
    let assembled = "identity\n\nsystem";
    let out = assemble_instructions(assembled, "extra rules");
    assert!(
        out.starts_with("identity"),
        "assembled prefix kept, not replaced"
    );
    assert!(out.contains("extra rules"), "configured text appended");
    assert!(
        out.contains("system") && out.contains("extra rules"),
        "both assembled + configured present"
    );
    assert!(
        out.contains("system\n\nextra rules"),
        "blank-line separator"
    );
}
