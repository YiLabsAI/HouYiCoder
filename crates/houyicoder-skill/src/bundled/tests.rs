//! Tests for built-in bundled skills.

use super::*;
use crate::invoke::{SubstitutionContext, prepare_body};

#[test]
fn test_bundled_skillify_loads() {
    let skills = bundled_skills();
    let skillify = skills
        .iter()
        .find(|s| s.name == "skillify")
        .expect("skillify bundled");
    assert!(skillify.user_invocable);
    assert!(skillify.disable_model_invocation);
    assert!(skillify.body_token_estimate() > 0);

    let body = prepare_body(skillify, None, &SubstitutionContext::default()).expect("prepare body");
    assert!(body.contains("{{userMessages}}"));
    assert!(!body.contains("Base directory for this skill:"));
}
