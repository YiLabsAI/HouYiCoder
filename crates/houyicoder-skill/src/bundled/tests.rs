//! Tests for built-in bundled skills.

use super::*;
use crate::definition::SkillProvenance;
use crate::invoke::{SubstitutionContext, prepare_body};

/// A compiled-in skill reports the bundled provenance, not a managed
/// installation, so the skills pane names it built-in.
#[test]
fn test_bundled_provenance() {
    let skills = bundled_skills();
    assert!(!skills.is_empty(), "the bundled skills load");
    for skill in &skills {
        assert_eq!(
            skill.source.provenance,
            SkillProvenance::Bundled,
            "{} is compiled in",
            skill.name
        );
    }
}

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

#[test]
fn test_bundled_deep_review_loads() {
    let skills = bundled_skills();
    let review = skills
        .iter()
        .find(|s| s.name == "deep-review")
        .expect("deep-review bundled");
    assert!(review.user_invocable);
    assert!(!review.disable_model_invocation);
    assert!(review.allowed_tools.is_empty());
    assert!(review.body_token_estimate() > 0);

    let body = prepare_body(
        review,
        Some("HEAD~1..HEAD"),
        &SubstitutionContext::default(),
    )
    .expect("prepare body");
    assert!(body.contains("Naming audit (Concern 2 - mandatory)"));
    assert!(body.contains("ARGUMENTS: HEAD~1..HEAD"));
    assert!(!body.contains("Base directory for this skill:"));
}
