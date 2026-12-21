//! The drill stack: opening a delegated agent row shows that child session's
//! own timeline, and a child can open its own children the same way, to any
//! depth.
//!
//! Each frame saves the parent session's reader, turn drill, cursor, and
//! filter, so Esc returns to exactly the row the user left.

use std::sync::Arc;

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::Line;

use super::state::{RecordFilter, TrajectoryDrill, TrajectorySelection};
use super::{
    BodyScroll, PaneSections, TrajectoryLog, TrajectoryRow, TrajectoryView, TrajectoryViewState,
    blank, line, sp, truncate_width,
};
use crate::state::App;
use crate::view::navigation::{ActionLabel, KeyLabel, key_hint};

/// Where the parent session was when one of its children was opened.
pub(crate) struct DrillFrame {
    /// Breadcrumb segment for the parent: main for the root session, else the
    /// agent label it was opened under.
    pub label: String,
    /// The parent's reader; None means the pane's root session reader.
    pub log: Option<Arc<dyn TrajectoryLog>>,
    /// Parent turn row index at the moment of drilling.
    pub turn_idx: usize,
    /// Parent turn drill active at the moment of drilling.
    pub drill: Option<TrajectoryDrill>,
    /// Parent list cursor at the moment of drilling.
    pub cursor: usize,
    /// Parent active record filter at the moment of drilling.
    pub filter: RecordFilter,
    /// Parent turn selection at the moment of drilling.
    pub selection: Option<TrajectorySelection>,
    /// Parent level-2 record index, if any.
    pub detail_record: Option<usize>,
}

/// The child sessions opened from the root, and the turn the newest one is
/// waiting to show.
#[derive(Default)]
pub(crate) struct DrillStack {
    /// One frame per opened child, root first; empty at the root session.
    pub frames: Vec<DrillFrame>,
    /// Active child log reader when depth is greater than zero.
    pub active_log: Option<Arc<dyn TrajectoryLog>>,
    /// Breadcrumb label of the open child session, None at the root.
    pub active_label: Option<String>,
    /// One-based child turn number waiting for the child log's turn list to land.
    pub pending_child_turn: Option<usize>,
    /// Whether drilling from the parent's failed filter should open the child's
    /// failed filter automatically when the child turn carries failures.
    pub prefer_failed_filter: bool,
    /// How many turns the open child hid before its window when it was last
    /// asked for older turns, so a walk that moved nothing is noticed.
    pub older_walk: Option<usize>,
}

impl DrillStack {
    /// Breadcrumb labels from the root session to the open child; empty at
    /// the root.
    pub(crate) fn breadcrumbs(&self, active_turn: Option<usize>) -> Vec<String> {
        let Some(active) = self.active_label.as_ref() else {
            return Vec::new();
        };
        let mut parts = Vec::with_capacity(self.frames.len() * 2 + 1);
        for frame in &self.frames {
            parts.push(frame.label.clone());
            if let Some(drill) = &frame.drill {
                parts.push(format!("T{}", drill.number));
            }
        }
        match active_turn {
            Some(turn) if turn > 1 => parts.push(format!("{active} · T{turn}")),
            _ => parts.push(active.clone()),
        }
        parts
    }

    /// Save the parent frame and switch to the child session reader.
    pub(crate) fn push(
        &mut self,
        frame: DrillFrame,
        child_log: Arc<dyn TrajectoryLog>,
        label: String,
        turn_number: usize,
        prefer_failed: bool,
    ) {
        self.frames.push(frame);
        self.active_log = Some(child_log);
        self.active_label = Some(label);
        self.pending_child_turn = Some(turn_number.max(1));
        self.prefer_failed_filter = prefer_failed;
        self.older_walk = None;
    }

    /// Return to the parent session, handing back its saved frame.
    pub(crate) fn pop(&mut self) -> Option<DrillFrame> {
        let frame = self.frames.pop()?;
        self.pending_child_turn = None;
        self.prefer_failed_filter = false;
        self.older_walk = None;
        self.active_log = frame.log.clone();
        self.active_label = if self.frames.is_empty() {
            None
        } else {
            Some(frame.label.clone())
        };
        Some(frame)
    }

    /// Close every opened child and return to the root session reader.
    pub(crate) fn reset(&mut self) {
        self.frames.clear();
        self.active_log = None;
        self.active_label = None;
        self.pending_child_turn = None;
        self.prefer_failed_filter = false;
        self.older_walk = None;
    }
}

/// Push the breadcrumb line at the top of a child session's header.
pub(super) fn push_breadcrumbs(
    header: &mut Vec<Line<'static>>,
    app: &App,
    turn_n: Option<usize>,
    width: u16,
) {
    let crumbs = app.ui.panes.trajectory.breadcrumbs(turn_n);
    if crumbs.is_empty() {
        return;
    }
    let sep = format!(" {} ", detect_glyph_set().arrow());
    let path = format!(" {}", crumbs.join(&sep));
    header.push(line(vec![sp(
        truncate_width(&path, width as usize),
        Color::DarkGray,
    )]));
}

/// Loading, failure, or empty state while resolving a drilled child session.
pub(super) fn draw_child_status(
    app: &App,
    width: u16,
    message: &'static str,
    color: Color,
) -> PaneSections {
    let mut header = Vec::new();
    push_breadcrumbs(&mut header, app, None, width);
    header.push(blank());
    (
        header,
        vec![line(vec![sp(message, color)])],
        vec![blank(), key_hint(&[(KeyLabel::Esc, ActionLabel::Back)])],
        BodyScroll::Cursor(0),
    )
}

/// Resolve a pending child-session drill once the child log's turn list lands,
/// returning a status frame while the child list is still loading or empty.
pub(super) fn resolve_child_turn(
    app: &App,
    area: Rect,
    active_log: Option<&Arc<dyn TrajectoryLog>>,
    traj: &TrajectoryView,
) -> Option<PaneSections> {
    let hint = app.ui.panes.trajectory.pending_child_turn()?;
    match traj.state {
        TrajectoryViewState::Loading => {
            return Some(draw_child_status(
                app,
                area.width,
                "  reading child session...",
                Color::DarkGray,
            ));
        }
        TrajectoryViewState::Failed => {
            return Some(draw_child_status(
                app,
                area.width,
                "  could not read child session",
                Color::Red,
            ));
        }
        TrajectoryViewState::Ready | TrajectoryViewState::LoadingMore => {}
    }
    if traj.rows.is_empty() {
        let (msg, color) = if traj.state == TrajectoryViewState::Ready {
            ("  this child session recorded no turns", Color::DarkGray)
        } else {
            ("  reading child session...", Color::DarkGray)
        };
        return Some(draw_child_status(app, area.width, msg, color));
    }
    let turns = || {
        traj.rows.iter().filter_map(|row| match row {
            TrajectoryRow::Turn(turn) => Some(turn),
            _ => None,
        })
    };
    let before_window = turns().next().is_some_and(|first| hint < first.n);
    let target = match turns().find(|turn| turn.n == hint) {
        Some(turn) => Some(turn),
        None if traj.state != TrajectoryViewState::Ready => None,
        // The waiting turn sits before the window, so walk back toward it.
        // A walk that leaves the window as it was cannot bring the turn into
        // view, and asking again would leave the drill waiting forever.
        None if traj.hidden_turns > 0
            && before_window
            && !app
                .ui
                .panes
                .trajectory
                .child_walk_stalled(traj.hidden_turns) =>
        {
            if let Some(log) = active_log {
                if hint == 1 {
                    log.load_earliest();
                } else {
                    log.load_older();
                }
            }
            None
        }
        None => turns().min_by_key(|turn| turn.n.abs_diff(hint)),
    };
    let Some(target_turn) = target else {
        return Some(draw_child_status(
            app,
            area.width,
            "  reading child session...",
            Color::DarkGray,
        ));
    };
    let drill = TrajectoryDrill {
        key: target_turn.key.clone(),
        number: target_turn.n,
        history_generation: traj.history_generation,
    };
    app.ui.panes.trajectory.set_drill(drill.clone());
    app.ui.panes.trajectory.clear_pending_child_turn();
    if let Some(log) = active_log {
        log.request_detail(&drill);
    }
    None
}
