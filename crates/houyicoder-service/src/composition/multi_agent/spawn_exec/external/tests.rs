//! Unit tests for the external ACP child's isolated session directory.

use super::*;

/// An explicit sessions-directory override in the definition env or its
/// passthrough list is kept instead of being replaced.
#[test]
fn test_isolate_keeps_override() {
    const KEY: &str = "HOUYICODER_SESSIONS_DIR";
    let mut env_spec = ExternalAcpSpec::default();
    env_spec
        .env
        .push((KEY.to_string(), "/custom/sessions".to_string()));
    let kept = isolate_child_spec(&env_spec);
    assert_eq!(kept.env, env_spec.env);
    let mut pass_spec = ExternalAcpSpec::default();
    pass_spec.passthrough_env.push(KEY.to_string());
    let passed = isolate_child_spec(&pass_spec);
    assert!(
        passed.env.is_empty(),
        "a passthrough entry already carries the override"
    );
}
