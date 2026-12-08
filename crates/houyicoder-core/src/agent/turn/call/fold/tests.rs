//! Tests for the length-recovery nudge text. A body cut resumes mid-thought,
//! while a reasoning-only cut asks the model to converge instead.

use super::resume_nudge_text;

#[test]
fn test_convergence_nudge_asks_answer() {
    let text = resume_nudge_text(true);
    assert!(
        text.contains("reasoning") && text.contains("conclusion"),
        "a reasoning-only cut asks the model to converge: {text}"
    );
    assert!(
        !text.contains("Pick up mid-thought"),
        "the mid-thought resume is not sent when the model cannot see that thought"
    );
}

#[test]
fn test_body_cut_nudge_resumes() {
    let text = resume_nudge_text(false);
    assert!(
        text.contains("Pick up mid-thought"),
        "a body cut resumes mid-thought: {text}"
    );
}
