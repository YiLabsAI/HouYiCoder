//! The capability panes' own tests: the review verdict styling and the
//! sign-off row's buttons.

use super::*;
use crate::composition::app;
use crate::state::Screen;
use crate::test_harness::render_text;

#[test]
fn test_review_uses_shared_verdict() {
    // The review pane delegates to the shared component, so a real verdict
    // is Cyan (monochrome), not Red.
    assert_eq!(components::verdict_style("real").fg, Some(Color::Cyan));
    assert_eq!(
        components::verdict_style("refuted").fg,
        Some(Color::DarkGray)
    );
}

#[test]
fn test_signoff_row_buttons() {
    let line = components::signoff_row(Verdict::Pending);
    let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(joined.contains("approve"));
    assert!(joined.contains("reject"));
}

/// The approve hint renders through the typed pair grammar, with no colon or
/// arrow chain carrying the action across to its result.
#[test]
fn test_approve_hint_uses_typed() {
    let line = approve_hint(true, &[(KeyLabel::Char('a'), ActionLabel::Approve)]);
    let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(joined.trim(), "a approve");
}

/// The verify pane names the key that acts on the outcome: a confirm when every
/// check passed, a rework when one failed.
#[test]
fn test_verify_shows_hints() {
    let mut app = app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Verify;
    app.set_stage(Stage::Verify);
    let out = render_text(&app, 100, 30);
    assert!(out.contains("a confirm"), "{out}");
    app.workflow.verify_result.passed = false;
    let out = render_text(&app, 100, 30);
    assert!(out.contains("checks failed  r rework"), "{out}");
}

mod permission;
