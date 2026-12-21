//! /trajectory pane key handlers: 3-level drill-down.
//! Level 0: Up/Down select, Page/Left/Right page, Enter expands, Esc closes.
//! Level 1: Up/Down select, Left/Right page, Tab filters, Enter and Esc step.
//! Level 2: Up/Down and PageUp/PageDown scroll, Left/Right step records, Esc back.

use crate::state::App;
use crate::state::TrajectoryPaneState;
use crate::state::enums::Pane;
use crate::view::line_wrap::truncate_width;
use crate::view::trajectory_pane;
use crate::view::trajectory_pane::state::RecordFilter;
use crate::view::trajectory_pane::{TrajectoryLog, TrajectoryRecordKind};
use crossterm::event::{KeyCode, KeyEvent};

/// The lines a key moves the level-2 body, the step the sibling detail panes
/// move theirs by: a page is a fixed ten lines rather than the pane's height,
/// so the step does not change with the terminal.
const DETAIL_PAGE_LINES: i16 = 10;

/// How many rows a PageUp or PageDown moves the level-0 and level-1 lists
/// before a draw has measured the visible rows: the same fixed ten-line step
/// the sibling panes use.
const LIST_PAGE_ROWS: usize = 10;

/// The list paging step: the rows the last draw showed, or the fixed fallback
/// before any draw has measured them.
fn list_page_rows(state: &TrajectoryPaneState) -> usize {
    match state.visible_rows() {
        0 => LIST_PAGE_ROWS,
        rows => rows,
    }
}

/// Record the turn the L0 cursor sits on, so a page that arrives under it can
/// put the cursor back on the same turn instead of the same row index.
fn note_selected_turn(app: &App) {
    note_turn(
        &app.ui.panes.trajectory,
        app.sessions.persistence.trajectory_log.as_deref(),
    );
}

/// The narrowed form of note_selected_turn the page helpers use, so they hold a
/// trajectory-state borrow and the log rather than the whole app.
fn note_turn(state: &TrajectoryPaneState, log: Option<&dyn TrajectoryLog>) {
    if state.level() != 0 {
        return;
    }
    if let Some(log) = log {
        trajectory_pane::note_selected_turn(state, &log.trajectory());
    }
}

/// Move the list cursor up a page, and widen the turn list at its top. A record
/// list has nothing behind it to read, so only the turn list pages.
fn page_up(state: &mut TrajectoryPaneState, log: Option<&dyn TrajectoryLog>) -> bool {
    let c = state.cursor();
    let went_up = c.saturating_sub(list_page_rows(state));
    state.set_cursor(went_up);
    if state.level() == 0
        && went_up == 0
        && let Some(log) = log
    {
        log.load_older();
    }
    note_turn(state, log);
    true
}

/// Move the list cursor down a page, stopping at the last row, and read toward
/// the tail at the turn list's last row when newer turns are hidden.
fn page_down(state: &mut TrajectoryPaneState, log: Option<&dyn TrajectoryLog>) -> bool {
    let c = state.cursor();
    let last = state.list_len().saturating_sub(1);
    let went_down = c.saturating_add(list_page_rows(state)).min(last);
    state.set_cursor(went_down);
    if state.level() == 0
        && went_down == last
        && let Some(log) = log
        && log.trajectory().newer_hidden > 0
    {
        log.load_newer();
    }
    note_turn(state, log);
    true
}

/// Jump to the head of the history at the turn list, and to the top of the list
/// in hand at the record levels.
fn trajectory_home(state: &mut TrajectoryPaneState, log: Option<&dyn TrajectoryLog>) -> bool {
    if state.level() == 0
        && let Some(log) = log
    {
        log.load_earliest();
        // The history's first turn, so the cursor lands on it once the head
        // page arrives. The tail is followed only when that first turn is also
        // the newest, so a later turn cannot pull the reader off it.
        let view = log.trajectory();
        state.select(1, view.history_generation);
        state.set_follow_tail(view.total_turns <= 1);
    }
    if state.level() < 2 {
        state.set_cursor(0);
    }
    true
}

/// Jump to the tail of the history at the turn list, and to the last row of the
/// list in hand at the record levels or when there is no paged history.
fn trajectory_end(state: &mut TrajectoryPaneState, log: Option<&dyn TrajectoryLog>) -> bool {
    match (state.level(), log) {
        (0, Some(log)) => {
            log.return_to_tail();
            // The history's newest turn, so the cursor lands on it once the
            // tail page arrives. The cursor itself is left alone: until then it
            // names a row of the window being replaced.
            let view = log.trajectory();
            trajectory_pane::select_newest_turn(state, &view);
        }
        // A record list, or a turn list with no paged history: the rows in
        // hand are the whole list, so the last one is the end.
        (1, _) | (0, None) => {
            let last = state.list_len().saturating_sub(1);
            state.set_cursor(last);
        }
        _ => {}
    }
    true
}

/// Move the record body when the record level is showing, and report whether
/// the key was one of its scroll keys. The same keys move a cursor at the list
/// levels, where the rows in hand hold no body of their own to move.
fn scroll_record_body(state: &TrajectoryPaneState, code: KeyCode) -> bool {
    if state.level() != 2 {
        return false;
    }
    let step = match code {
        KeyCode::Up => -1,
        KeyCode::Down => 1,
        KeyCode::PageUp => -DETAIL_PAGE_LINES,
        KeyCode::PageDown => DETAIL_PAGE_LINES,
        _ => return false,
    };
    state.scroll_detail(step);
    true
}

/// Handle a key when the /trajectory pane is active. Returns true if the key
/// was consumed (the caller should not fall through to generic input).
///
/// The list is an audit trail with a direction in time, so it does not wrap: Up
/// from the oldest loaded turn stays there and Down from the newest stays there.
/// Wrapping would jump a thousand-turn history from end to start on one
/// keystroke and destroy the sense of where the user is.
pub fn handle(app: &mut App, k: KeyEvent) -> bool {
    // The record level shows the whole body of one record, so its scroll keys
    // move the view rather than a cursor: which record is shown was chosen a
    // level up. They are answered before the table below, which reads a key as
    // a move of the cursor over the rows in hand.
    if scroll_record_body(&app.ui.panes.trajectory, k.code) {
        return true;
    }
    match k.code {
        KeyCode::Up => {
            let c = app.ui.panes.trajectory.cursor();
            if c == 0 && app.ui.panes.trajectory.level() == 0 {
                // At the top of the loaded turn list there is nowhere to
                // move, so widen it: the pane loads the tail first and
                // older history arrives a page at a time. Only the turn
                // list widens: at the record levels the window is not what
                // the user is moving in, and loading behind it would
                // re-point the drilled turn under them.
                if let Some(log) = app.sessions.persistence.trajectory_log.as_ref() {
                    log.load_older();
                }
            }
            app.ui.panes.trajectory.set_cursor(c.saturating_sub(1));
            note_selected_turn(app);
            true
        }
        KeyCode::Down => {
            let c = app.ui.panes.trajectory.cursor();
            let last = app.ui.panes.trajectory.list_len().saturating_sub(1);
            // Saturating: the pane opens with a cursor that asks for the
            // last row, and before the first page lands there is no row to
            // clamp it against.
            let state = &mut app.ui.panes.trajectory;
            state.set_cursor(c.saturating_add(1).min(last));
            // At the last loaded row there is nowhere to move, so widen the
            // window toward newer turns, the same step-at-a-time read Up
            // does at the top. Only the turn list widens, and only when the
            // window has newer turns hidden: at the tail there is nothing
            // newer to read.
            if app.ui.panes.trajectory.level() == 0
                && c == last
                && let Some(log) = app.sessions.persistence.trajectory_log.as_ref()
                && log.trajectory().newer_hidden > 0
            {
                log.load_newer();
            }
            note_selected_turn(app);
            true
        }
        KeyCode::PageUp | KeyCode::Left | KeyCode::PageDown | KeyCode::Right => {
            let forward = matches!(k.code, KeyCode::PageDown | KeyCode::Right);
            let horizontal = matches!(k.code, KeyCode::Left | KeyCode::Right);
            if horizontal && app.ui.panes.trajectory.level() == 2 {
                trajectory_pane::step_detail_record(app, forward);
                return true;
            }
            let log = app.sessions.persistence.trajectory_log.as_deref();
            if forward {
                page_down(&mut app.ui.panes.trajectory, log)
            } else {
                page_up(&mut app.ui.panes.trajectory, log)
            }
        }
        // At the turn list these are the ends of the history, not the ends of
        // the loaded window: the window slides, so its first and last rows are
        // only the first and last turns once the pane has read the head or the
        // tail. At the record levels they stay the ends of the list in hand,
        // which the window moves would otherwise re-point under the drill.
        KeyCode::Home => {
            let log = app.sessions.persistence.trajectory_log.as_deref();
            trajectory_home(&mut app.ui.panes.trajectory, log)
        }
        KeyCode::End => {
            let log = app.sessions.persistence.trajectory_log.as_deref();
            trajectory_end(&mut app.ui.panes.trajectory, log)
        }
        KeyCode::Tab if app.ui.panes.trajectory.level() == 1 => {
            trajectory_pane::cycle_record_filter(app, true);
            true
        }
        KeyCode::BackTab if app.ui.panes.trajectory.level() == 1 => {
            trajectory_pane::cycle_record_filter(app, false);
            true
        }
        KeyCode::Enter if app.ui.input.editor.is_empty() => {
            let state = &app.ui.panes.trajectory;
            let log = state.active_log(app.sessions.persistence.trajectory_log.as_ref());
            enter_trajectory(&mut app.ui.panes.trajectory, log.as_deref())
        }
        // An ordinary character is not the pane's to keep: it closes the pane
        // and falls through to the input box. The shared pane policy would
        // otherwise drop it, and this pane's contract says a character key is
        // not intercepted. Closing first is what keeps that from typing into a
        // box the pane is covering.
        KeyCode::Char(_) => {
            app.ui.panes.trajectory.close_child_sessions();
            app.ui.navigation.pane = Pane::Transcript;
            // Closing the pane must also leave the viewport that drew it: a
            // pane closed while Scroll still owns the screen would send the
            // character to a box the user cannot see.
            app.enter_working_viewport();
            false
        }
        KeyCode::Esc => {
            let level = app.ui.panes.trajectory.level();
            match level {
                0 => {
                    app.ui.panes.trajectory.close_child_sessions();
                    app.ui.navigation.pane = Pane::Transcript;
                    app.enter_working_viewport();
                }
                // Back at the turn list, the cursor returns to the turn the
                // drill started from rather than the first row: the drill is a
                // look at one turn, and leaving it must not move the user
                // elsewhere in the history. The row index is the fallback; the
                // selection is what the draw restores from, so a page that
                // arrived during the drill still lands on the same turn.
                1 => {
                    if !app.ui.panes.trajectory.close_child_session() {
                        app.ui.panes.trajectory.set_level(0);
                        app.ui.panes.trajectory.set_record_filter(RecordFilter::All);
                        app.ui.panes.trajectory.set_detail_record(None);
                        // The row index is only a fallback for a drill whose turn
                        // the window no longer holds. The selection the drill
                        // recorded is what the draw restores the cursor from, so
                        // recording it again here would rewrite it from whatever
                        // turn the index happens to name now.
                        app.ui
                            .panes
                            .trajectory
                            .set_cursor(app.ui.panes.trajectory.turn_idx());
                        app.ui.panes.trajectory.clear_drill();
                    }
                }
                // The record levels keep their cursor: the user was looking at
                // one record, and stepping back shows the list it came from.
                _ => {
                    app.ui.panes.trajectory.set_detail_record(None);
                    app.ui.panes.trajectory.set_level(level - 1);
                }
            }
            true
        }
        _ => false,
    }
}

fn enter_trajectory(state: &mut TrajectoryPaneState, log: Option<&dyn TrajectoryLog>) -> bool {
    let level = state.level();
    if level == 0 && state.list_len() > 0 {
        state.set_turn_idx(state.cursor());
        note_turn(state, log);
        if let Some(log) = log {
            trajectory_pane::note_drilled_row(state, &log.trajectory());
            if let Some(drill) = state.drill() {
                log.request_detail(&drill);
            }
        }
        state.set_record_filter(RecordFilter::All);
        state.set_detail_record(None);
        state.set_level(1);
        state.set_cursor(0);
    } else if level == 1 && !state.at_bg() {
        if state.pending_child_turn().is_some() {
            return true;
        }
        let orig_idx = trajectory_pane::resolve_detail_record(state, log);
        if let Some(log) = log
            && let Some(drill) = state.drill()
        {
            let detail = log.detail(&drill.key);
            if let Some(record) = detail.records.get(orig_idx) {
                if record.kind == TrajectoryRecordKind::Agent
                    && let Some(delegation) = &record.child_delegation
                    && let Some(child_log) = log.child_trajectory(&delegation.session_id)
                {
                    let agent = record.name.as_deref().unwrap_or("agent");
                    let summary = truncate_width(&record.summary, 28);
                    let child_label = if summary.is_empty() {
                        agent.to_string()
                    } else {
                        format!("{agent} · {summary}")
                    };
                    let prefer_failed = state.record_filter() == RecordFilter::Failed;
                    state.open_child_session(
                        child_log,
                        child_label,
                        delegation.turn_number,
                        prefer_failed,
                    );
                    return true;
                }
                if record.body_deferred {
                    log.request_record(&drill.key, orig_idx);
                }
            }
        }
        state.reset_detail_offset();
        state.set_level(2);
    }
    true
}

#[cfg(test)]
mod tests;
