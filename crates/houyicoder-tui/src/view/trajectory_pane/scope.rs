//! Scope stack for drilling from a delegated Agent row into that child
//! session's own trajectory, at arbitrary nesting depth.
//!
//! Each pushed frame holds the parent scope's log handle, active turn drill,
//! cursor, and filter so pressing Esc restores the exact parent position.

use std::sync::Arc;

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::text::Line;

use super::state::{RecordFilter, TrajectoryDrill, TrajectorySelection};
use super::{
    BodyScroll, TrajectoryLog, TrajectoryRow, TrajectoryView, TrajectoryViewState, blank, line, sp,
    truncate_width,
};
use crate::state::App;
use crate::view::navigation::key_hint;

/// Saved position of one parent trajectory scope while a child scope is open.
pub(crate) struct TrajectoryScopeFrame {
    /// Breadcrumb segment for this scope (main at depth 0, or the agent label).
    pub label: String,
    /// Log reader for this scope; None means the pane's root log.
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

/// Active child-scope stack and pending child-turn resolution state.
#[derive(Default)]
pub(crate) struct TrajectoryScopeState {
    /// Parent scopes pushed when drilling into child sessions; empty at root.
    pub stack: Vec<TrajectoryScopeFrame>,
    /// Active child log reader when depth is greater than zero.
    pub active_log: Option<Arc<dyn TrajectoryLog>>,
    /// Breadcrumb label of the active child scope when depth is greater than zero.
    pub active_label: Option<String>,
    /// One-based child turn number waiting for the child log's turn list to land.
    pub pending_child_turn: Option<usize>,
    /// Whether drilling from the parent's failed filter should open the child's
    /// failed filter automatically when the child turn carries failures.
    pub prefer_failed_filter: bool,
}

impl TrajectoryScopeState {
    /// Build breadcrumb labels from root to the active child scope. Empty at
    /// root (depth zero).
    pub(crate) fn breadcrumbs(&self, active_turn: Option<usize>) -> Vec<String> {
        let Some(active) = self.active_label.as_ref() else {
            return Vec::new();
        };
        let mut parts = Vec::with_capacity(self.stack.len() * 2 + 1);
        for frame in &self.stack {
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

    /// Push a parent frame and switch into the child log scope.
    pub(crate) fn push(
        &mut self,
        frame: TrajectoryScopeFrame,
        child_log: Arc<dyn TrajectoryLog>,
        label: String,
        turn_hint: usize,
        prefer_failed: bool,
    ) {
        self.stack.push(frame);
        self.active_log = Some(child_log);
        self.active_label = Some(label);
        self.pending_child_turn = Some(turn_hint.max(1));
        self.prefer_failed_filter = prefer_failed;
    }

    /// Pop back to the immediate parent scope, returning its saved state.
    pub(crate) fn pop(&mut self) -> Option<TrajectoryScopeFrame> {
        let frame = self.stack.pop()?;
        self.pending_child_turn = None;
        self.prefer_failed_filter = false;
        self.active_log = frame.log.clone();
        self.active_label = if self.stack.is_empty() {
            None
        } else {
            Some(frame.label.clone())
        };
        Some(frame)
    }

    /// Clear all pushed scopes and return to the root session log.
    pub(crate) fn reset(&mut self) {
        self.stack.clear();
        self.active_log = None;
        self.active_label = None;
        self.pending_child_turn = None;
        self.prefer_failed_filter = false;
    }
}

/// Push the scope breadcrumb line at the top of a child session's header.
pub(super) fn push_breadcrumbs(
    header: &mut Vec<Line<'static>>,
    app: &App,
    turn_n: Option<usize>,
    width: u16,
) {
    let crumbs = app.ui.trajectory.breadcrumbs(turn_n);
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

/// Rendered sections and scroll state returned by one pane draw helper.
pub(super) type PaneSections = (
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    BodyScroll,
);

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
        vec![blank(), key_hint(&[("Esc", "back")])],
        BodyScroll::Cursor(0),
    )
}

/// Resolve a pending child-session drill once the child log's turn list lands,
/// returning a status frame while the child list is still loading or empty.
pub(super) fn resolve_pending_child_scope(
    app: &App,
    area: Rect,
    active_log: Option<&Arc<dyn TrajectoryLog>>,
    traj: &TrajectoryView,
) -> Option<PaneSections> {
    let hint = app.ui.trajectory.pending_child_turn()?;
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
    let target = traj
        .rows
        .iter()
        .find_map(|row| match row {
            TrajectoryRow::Turn(turn) if turn.n == hint => Some(turn),
            _ => None,
        })
        .or_else(|| {
            (traj.state == TrajectoryViewState::Ready && traj.hidden_turns == 0).then(|| {
                traj.rows.iter().rev().find_map(|row| match row {
                    TrajectoryRow::Turn(turn) => Some(turn),
                    _ => None,
                })
            })?
        });
    let Some(target_turn) = target else {
        if traj.hidden_turns > 0
            && let Some(log) = active_log
        {
            if hint == 1 {
                log.load_earliest();
            } else {
                log.load_older();
            }
        }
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
    app.ui.trajectory.set_drill(drill.clone());
    app.ui.trajectory.clear_pending_child_turn();
    if let Some(log) = active_log {
        log.request_detail(&drill);
    }
    None
}
