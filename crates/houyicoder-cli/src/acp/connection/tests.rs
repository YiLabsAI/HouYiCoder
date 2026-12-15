//! Capability parsing tests: what an initialize request switches on.

use super::elicitation_from_params;
use houyicoder_protocol::acp_wire::{
    ClientCapabilities, ElicitationCapabilities, ElicitationFormCapabilities, InitializeRequest,
};
use serde_json::json;

#[test]
fn test_form_capability_read() {
    let form = InitializeRequest {
        client_capabilities: ClientCapabilities {
            elicitation: Some(ElicitationCapabilities {
                form: Some(ElicitationFormCapabilities::default()),
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let form = serde_json::to_value(&form).expect("request serializes");
    assert!(elicitation_from_params(Some(&form)));

    let null = json!({
        "protocolVersion": 1,
        "clientCapabilities": {"elicitation": null}
    });
    assert!(!elicitation_from_params(Some(&null)));
    let quiet = json!({"protocolVersion": 1, "clientCapabilities": {}});
    assert!(!elicitation_from_params(Some(&quiet)));
    assert!(!elicitation_from_params(None));
}
