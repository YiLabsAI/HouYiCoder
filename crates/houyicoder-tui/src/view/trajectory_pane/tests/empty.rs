//! Empty-state tests for the trajectory pane: a pane with no log attached and
//! a drill whose rows are gone show an honest message instead of fabricated
//! data.

use super::super::*;
use super::fixtures::{turn, view, view_of};
use super::scenario_app;
use crate::composition::app;
use crate::state::{Pane, Screen};
use crate::test_harness::render_text;

#[test]
fn test_no_log_trajectory_empty() {
    let mut app = app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Trajectory;
    let out = render_text(&app, 100, 40);
    assert!(
        out.contains("no turns recorded yet"),
        "a pane with no log attached states there is no trajectory history: {out}"
    );
    assert!(
        !out.contains("fix the permission pipeline crash"),
        "no fabricated rows are drawn: {out}"
    );
}

#[test]
fn test_no_log_detail_empty() {
    let mut app = app();
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Trajectory;
    app.ui.panes.trajectory.set_drill(TrajectoryDrill {
        key: TrajectoryTurnKey::from_opening_event("sample-1"),
        number: 1,
        history_generation: 0,
    });
    app.ui.panes.trajectory.set_level(1);
    let out = render_text(&app, 100, 40);
    assert!(
        out.contains("the turn this detail was about is no longer loaded"),
        "no log attached renders no fabricated detail: {out}"
    );
    assert!(!out.contains("fix the permission pipeline crash"), "{out}");
    let drill = app.ui.panes.trajectory.drill();
    let detail = detail_for(&app, drill.as_ref());
    assert_eq!(detail.state, TrajectoryDetailState::Unavailable);
    assert_eq!(resolve_detail_record(&app.ui.panes.trajectory, None), 0);
}

#[test]
fn test_empty_rows_drill_gone() {
    let mut app = scenario_app(view(Vec::new()), TrajectoryDetailView::default());
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Trajectory;
    app.ui.panes.trajectory.set_level(1);
    let out = render_text(&app, 100, 40);
    assert!(
        out.contains("the turn this detail was about is no longer loaded"),
        "a level without rows says the turn is not loaded: {out}"
    );
}

#[test]
fn test_unavailable_detail_gone() {
    let mut app = scenario_app(
        view_of(vec![turn(1, "one")]),
        TrajectoryDetailView {
            state: TrajectoryDetailState::Unavailable,
            ..Default::default()
        },
    );
    app.ui.navigation.screen = Screen::Working;
    app.ui.navigation.pane = Pane::Trajectory;
    app.ui.panes.trajectory.set_level(1);
    let out = render_text(&app, 100, 40);
    assert!(
        out.contains("the turn this detail was about is no longer loaded"),
        "an unavailable detail does not claim to be loading: {out}"
    );
}
