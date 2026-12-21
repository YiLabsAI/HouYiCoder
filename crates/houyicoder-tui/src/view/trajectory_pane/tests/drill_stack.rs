//! Tests for subagent trajectory drilling: the agents filter, nested child
//! drill stack, breadcrumbs, failed-filter linking, and missing/empty fallbacks.

use std::collections::HashMap;
use std::slice::from_ref;
use std::sync::Arc;

use crossterm::event::KeyCode;

use super::fixtures::{lines_text, record_of, turn, view_of};
use super::*;
use crate::keys::handle_working;
use crate::state::Pane;
use crate::test_harness::{key, render_text, working_app};
use crate::view::trajectory_pane::state::RecordFilter;

#[derive(Clone)]
struct LogFixture {
    view: TrajectoryView,
    details: HashMap<String, TrajectoryDetailView>,
    children: HashMap<String, Arc<dyn TrajectoryLog>>,
}

struct FixtureLog(LogFixture);

impl TrajectoryLog for FixtureLog {
    fn trajectory(&self) -> Arc<TrajectoryView> {
        Arc::new(self.0.view.clone())
    }
    fn load_older(&self) {}
    fn load_newer(&self) {}
    fn load_earliest(&self) {}
    fn return_to_tail(&self) {}
    fn request_detail(&self, _drill: &TrajectoryDrill) {}
    fn detail(&self, key: &TrajectoryTurnKey) -> Arc<TrajectoryDetailView> {
        Arc::new(
            self.0
                .details
                .get(key.as_str())
                .cloned()
                .unwrap_or_default(),
        )
    }
    fn child_trajectory(&self, child_session_id: &str) -> Option<Arc<dyn TrajectoryLog>> {
        self.0.children.get(child_session_id).cloned()
    }
}

fn agent_record(summary: &str, child_id: &str, failures: usize) -> TrajectoryRecord {
    let mut rec = record_of(TrajectoryRecordKind::Agent, None);
    rec.name = Some("explore".into());
    rec.summary = summary.into();
    rec.failures = failures;
    rec.duration_ms = 8_000;
    rec.child_delegation = Some(ChildDelegation {
        session_id: child_id.into(),
        turn_number: 1,
    });
    rec
}

fn drill_app() -> App {
    let mut grandchild_tool = record_of(TrajectoryRecordKind::Tool, Some("read"));
    grandchild_tool.summary = "grandchild read target".into();
    grandchild_tool.output = Some("grandchild full body".into());
    let mut gt = turn(1, "grandchild task");
    gt.key = TrajectoryTurnKey::from_opening_event("gc-t1");
    let grandchild_log: Arc<dyn TrajectoryLog> = Arc::new(FixtureLog(LogFixture {
        view: view_of(vec![gt.clone()]),
        details: HashMap::from([(
            "gc-t1".into(),
            TrajectoryDetailView {
                state: TrajectoryDetailState::Ready,
                turn: Some(gt),
                records: vec![grandchild_tool],
                truncated: false,
            },
        )]),
        children: HashMap::new(),
    }));

    let mut child_records = Vec::new();
    let mut child_fail = record_of(TrajectoryRecordKind::Tool, None);
    child_fail.summary = "child failed cmd".into();
    child_fail.outcome = RecordOutcome::Failed;
    child_fail.failures = 1;
    child_records.push(child_fail);
    child_records.push(agent_record("inspect grandchild", "grandchild-1", 0));
    for i in 0..25 {
        let mut r = record_of(TrajectoryRecordKind::Tool, None);
        r.summary = format!("child step {i}");
        child_records.push(r);
    }
    let mut ct = turn(1, "child task");
    ct.key = TrajectoryTurnKey::from_opening_event("c-t1");
    let child_log: Arc<dyn TrajectoryLog> = Arc::new(FixtureLog(LogFixture {
        view: view_of(vec![ct.clone()]),
        details: HashMap::from([(
            "c-t1".into(),
            TrajectoryDetailView {
                state: TrajectoryDetailState::Ready,
                turn: Some(ct),
                records: child_records,
                truncated: false,
            },
        )]),
        children: HashMap::from([("grandchild-1".into(), grandchild_log)]),
    }));

    let mut root_records = Vec::new();
    for i in 0..25 {
        let mut r = record_of(TrajectoryRecordKind::Tool, Some("read"));
        r.summary = format!("root step {i}");
        root_records.push(r);
    }
    root_records[2] = agent_record("audit child (2 calls · 1 failed)", "child-1", 1);
    root_records[5] = agent_record("missing external child", "missing-1", 0);
    root_records[5].output = Some("external summary body".into());
    let mut rt = turn(1, "root task");
    rt.key = TrajectoryTurnKey::from_opening_event("r-t1");
    let root_log: Arc<dyn TrajectoryLog> = Arc::new(FixtureLog(LogFixture {
        view: view_of(vec![rt.clone()]),
        details: HashMap::from([(
            "r-t1".into(),
            TrajectoryDetailView {
                state: TrajectoryDetailState::Ready,
                turn: Some(rt),
                records: root_records,
                truncated: false,
            },
        )]),
        children: HashMap::from([("child-1".into(), child_log)]),
    }));

    let mut app = working_app();
    app.ui.navigation.pane = Pane::Trajectory;
    app.sessions.persistence.trajectory_log = Some(root_log);
    app.ui.panes.trajectory.set_level(0);
    app.ui.panes.trajectory.set_list_len(1);
    app
}

#[test]
fn test_agents_filter_keeps_agents() {
    let mut records = vec![record_of(TrajectoryRecordKind::Tool, Some("read")); 30];
    records[3] = agent_record("agent one", "c1", 0);
    records[12] = agent_record("agent two", "c2", 1);
    let facts = TurnFacts::of(&records);
    assert_eq!(facts.agent_rows, 2);
    assert_eq!(
        filter::visible_indices(&records, RecordFilter::Agents),
        vec![3, 12]
    );
    let bar = filter::filter_status_line(&records, &facts, RecordFilter::Agents, 0, 2, 120);
    let text = lines_text(from_ref(&bar));
    assert!(text.contains("[agents 2]"), "{text:?}");
    let narrow = filter::filter_status_line(&records, &facts, RecordFilter::Agents, 0, 2, 20);
    assert!(lines_text(from_ref(&narrow)).starts_with("[agents]"));
}

#[test]
fn test_nested_child_drill_renders() {
    let mut app = drill_app();
    let l0 = render_text(&app, 120, 28);
    assert!(l0.contains("root task"), "{l0}");
    handle_working(&mut app, key(KeyCode::Enter));
    let l1 = render_text(&app, 120, 28);
    assert!(l1.contains("agents 2"), "{l1}");

    // Filter to Agents so cursor 0 is child-1, then drill into child-1.
    for _ in 0..6 {
        if app.ui.panes.trajectory.record_filter() == RecordFilter::Agents {
            break;
        }
        handle_working(&mut app, key(KeyCode::Tab));
    }
    assert_eq!(
        app.ui.panes.trajectory.record_filter(),
        RecordFilter::Agents
    );
    handle_working(&mut app, key(KeyCode::Enter));
    let child_screen = render_text(&app, 120, 28);
    assert!(child_screen.contains("main"), "{child_screen}");
    assert!(child_screen.contains("T1"), "{child_screen}");
    assert!(child_screen.contains("explore"), "{child_screen}");
    assert!(child_screen.contains("child failed cmd"), "{child_screen}");

    // Move to grandchild agent row and drill one level deeper.
    handle_working(&mut app, key(KeyCode::Down));
    handle_working(&mut app, key(KeyCode::Enter));
    let gc_screen = render_text(&app, 120, 28);
    assert!(gc_screen.contains("grandchild read target"), "{gc_screen}");
    assert!(gc_screen.contains("inspect grandchild"), "{gc_screen}");

    // Open L2 inside grandchild, then Esc all the way back restoring filter.
    handle_working(&mut app, key(KeyCode::Enter));
    let gc_l2 = render_text(&app, 120, 28);
    assert!(gc_l2.contains("grandchild full body"), "{gc_l2}");
    assert_eq!(app.ui.panes.trajectory.level(), 2);

    handle_working(&mut app, key(KeyCode::Esc));
    assert_eq!(app.ui.panes.trajectory.level(), 1);
    let back_gc = render_text(&app, 120, 28);
    assert!(back_gc.contains("grandchild read target"), "{back_gc}");

    handle_working(&mut app, key(KeyCode::Esc));
    assert_eq!(app.ui.panes.trajectory.level(), 1);
    assert_eq!(app.ui.panes.trajectory.cursor(), 1);
    let back_child = render_text(&app, 120, 28);
    assert!(back_child.contains("child failed cmd"), "{back_child}");

    handle_working(&mut app, key(KeyCode::Esc));
    assert_eq!(app.ui.panes.trajectory.level(), 1);
    assert_eq!(
        app.ui.panes.trajectory.record_filter(),
        RecordFilter::Agents
    );
    assert_eq!(app.ui.panes.trajectory.cursor(), 0);
    let back_root_l1 = render_text(&app, 120, 28);
    assert!(back_root_l1.contains("[agents 2]"), "{back_root_l1}");

    handle_working(&mut app, key(KeyCode::Esc));
    assert_eq!(app.ui.panes.trajectory.level(), 0);
}

#[test]
fn test_failed_filter_links_child() {
    let mut app = drill_app();
    drop(render_text(&app, 120, 28));
    handle_working(&mut app, key(KeyCode::Enter));
    drop(render_text(&app, 120, 28));
    handle_working(&mut app, key(KeyCode::Tab));
    assert_eq!(
        app.ui.panes.trajectory.record_filter(),
        RecordFilter::Failed
    );
    handle_working(&mut app, key(KeyCode::Enter));
    drop(render_text(&app, 120, 28));
    assert_eq!(
        app.ui.panes.trajectory.record_filter(),
        RecordFilter::Failed,
        "child with failures opens directly on the failed filter"
    );
}

#[test]
fn test_missing_child_opens_summary() {
    let mut app = drill_app();
    drop(render_text(&app, 120, 28));
    handle_working(&mut app, key(KeyCode::Enter));
    drop(render_text(&app, 120, 28));
    handle_working(&mut app, key(KeyCode::Tab));
    handle_working(&mut app, key(KeyCode::Tab));
    handle_working(&mut app, key(KeyCode::Down));
    handle_working(&mut app, key(KeyCode::Enter));
    let screen = render_text(&app, 120, 28);
    assert_eq!(app.ui.panes.trajectory.level(), 2);
    assert!(screen.contains("external summary body"), "{screen}");
}

#[test]
fn test_empty_child_shows_notice() {
    let mut app = drill_app();
    for (view_state, expected) in [
        (TrajectoryViewState::Loading, "reading child session"),
        (TrajectoryViewState::Failed, "could not read child session"),
        (
            TrajectoryViewState::Ready,
            "this child session recorded no turns",
        ),
    ] {
        let child: Arc<dyn TrajectoryLog> = Arc::new(FixtureLog(LogFixture {
            view: TrajectoryView {
                state: view_state,
                ..TrajectoryView::default()
            },
            details: HashMap::new(),
            children: HashMap::new(),
        }));
        app.ui
            .panes
            .trajectory
            .open_child_session(child, "explore (empty)".into(), 1, false);
        let screen = render_text(&app, 100, 24);
        assert!(screen.contains(expected), "{screen}");
        assert!(screen.contains("explore (empty)"), "{screen}");
        handle_working(&mut app, key(KeyCode::Esc));
        assert!(!app.ui.panes.trajectory.in_child_session());
    }
}

/// A child window that reports a turn before its first row but cannot walk
/// back to it must not leave the drill waiting: once a walk leaves the window
/// unchanged, the drill opens the nearest turn it has.
#[test]
fn test_child_drill_never_stalls() {
    let app = drill_app();
    let mut first = turn(2, "leg one");
    first.key = TrajectoryTurnKey::from_opening_event("c-t2");
    let mut second = turn(3, "leg two");
    second.key = TrajectoryTurnKey::from_opening_event("c-t3");
    let mut step = record_of(TrajectoryRecordKind::Tool, None);
    step.summary = "first leg step".into();
    let child: Arc<dyn TrajectoryLog> = Arc::new(FixtureLog(LogFixture {
        view: TrajectoryView {
            hidden_turns: 1,
            total_turns: 3,
            ..view_of(vec![first.clone(), second])
        },
        details: HashMap::from([(
            "c-t2".into(),
            TrajectoryDetailView {
                state: TrajectoryDetailState::Ready,
                turn: Some(first),
                records: vec![step],
                truncated: false,
            },
        )]),
        children: HashMap::new(),
    }));
    app.ui
        .panes
        .trajectory
        .open_child_session(child, "explore".into(), 1, false);
    let mut screen = String::new();
    for _ in 0..3 {
        screen = render_text(&app, 100, 24);
    }
    assert!(!screen.contains("reading child session"), "{screen}");
    assert!(screen.contains("first leg step"), "{screen}");
}
