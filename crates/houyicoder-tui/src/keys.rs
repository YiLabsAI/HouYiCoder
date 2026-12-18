//! Key routing for screens, overlays, panes, and text input.
//! Higher-priority surfaces consume a key before the working input handler.

pub(crate) mod filter;
mod fleet;
mod login;
mod skill_picker;
pub use login::{handle_console, handle_login};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::agent_message::ClientCommand;
#[cfg(test)]
use crate::state::Stage;
use crate::state::{App, Pane, TrustChoice, ViewportMode};
use crate::view::todo_list::is_expandable;

mod input;
pub(crate) mod pane_predicates;
pub(crate) use pane_predicates::pane_replaces_input;
use pane_predicates::{
    pane_approvable, pane_navigable, pane_owns_esc, pane_rejectable, pane_reworkable,
};

mod palette;

/// Working surface keys: respect open overlays, else dispatch by viewport
/// mode (Scroll takes over; Focus handles only action keys; Working is full
/// input).
pub fn handle_working(app: &mut App, k: KeyEvent) {
    if app.ui.navigation.viewport == ViewportMode::Scroll {
        pager::handle_scroll(app, k);
        return;
    }
    // Clear a lingering name editor when focus leaves the Status pane (an
    // approval/Focus takeover or a /command that switches pane would otherwise
    // leave an invisible Some, so the next 'e' inserts into the stale buffer
    // instead of opening fresh. A session switch clears the editor in the
    // session-local reset; this covers the in-session pane switches.
    if app.ui.navigation.pane != Pane::Status {
        app.ui.navigation.status_pane.name_edit = None;
    }
    // /permission pane: nav and sub-mode entry keys live in the pane's own
    // handler. In a typed sub-mode (add / remove / search) the key falls
    // through so the user can type the spec and Enter to submit.
    if handle_permission_key(app, k) {
        return;
    }
    if fold_chord(app, k) {
        handle_ctrl_o(app);
        return;
    }
    // Shift+Up/Down exits a drilled-in teammate view back to the fleet,
    // ignoring whether the viewed child is still running. A per-turn Esc
    // cancel does not stop the run, so an Esc-based exit could trap the
    // user behind a child that never idles. Outside a teammate view the
    // same keys move the fleet selection.
    if app.ui.teammate_view.is_some()
        && k.modifiers.contains(KeyModifiers::SHIFT)
        && matches!(k.code, KeyCode::Up | KeyCode::Down)
    {
        app.exit_teammate_view();
        return;
    }
    // The strip holds the keyboard once the user has moved into it: Enter
    // there opens the highlighted child instead of sending the draft, and Up
    // at the top hands the keyboard back to the input box.
    if app.ui.fleet.is_focused() && app.dispatch_fleet_key(k) {
        return;
    }
    // Shift+Up/Down move the footer-strip fleet selection before input
    // handling so it works even while the input box has focus.
    let fleet_len = app.sessions.current.capabilities.fleet.entries.len();
    if fleet::fleet_shift_selected(&mut app.ui.fleet, fleet_len, app.ui.navigation.viewport, k) {
        return;
    }
    // Status-name edit: a focused input mode on the /status Status tab. Takes
    // priority so typed chars edit the buffer instead of cycling tabs or
    // hitting the generic pane arms.
    if app.ui.navigation.pane == Pane::Status && app.ui.navigation.status_pane.name_edit.is_some() {
        handle_status_name_edit(app, k);
        return;
    }
    if app.ui.navigation.resume_picker.open {
        handle_resume_picker(app, k);
        return;
    }
    if app.ui.navigation.palette.open {
        palette::handle_palette(app, k);
        return;
    }
    if app.ui.navigation.skill_picker.open && skill_picker::handle(app, k) {
        return; // consumed by picker (Up/Down/Enter/Esc/Backspace)
    }
    // Esc while viewing a teammate returns to the main session, which is what
    // Esc means everywhere else in the product: leave one level. It must never
    // cancel the viewed child's turn. A per-turn cancel is destructive — it
    // throws away work the child may have spent a long time on, and it leaves
    // a half-written protocol tag in the transcript — while leaving the view
    // costs the user nothing, since the child keeps running and the strip still
    // lists it. A pane that owns Esc closes first.
    if app.ui.teammate_view.is_some()
        && k.code == KeyCode::Esc
        && !pane_owns_esc(app.ui.navigation.pane)
    {
        app.exit_teammate_view();
        return;
    }
    // Stopping the viewed child is its own keystroke. It used to share Esc
    // with leaving the view, which made the destructive meaning reachable by
    // the muscle memory for the harmless one; a dedicated chord keeps the
    // ability without putting it under a key people press to go back.
    if app.ui.teammate_view.is_some()
        && k.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(k.code, KeyCode::Char('x' | 'X'))
        && !pane_owns_esc(app.ui.navigation.pane)
    {
        app.kill_viewed_child();
        return;
    }
    // A pane owns its keys wherever it is drawn, and Focus draws it full
    // screen. Without this the pane is rendered but dead: its characters,
    // Enter, and Home/End never arrive, and Esc would fold the viewport
    // instead of closing the pane.
    if app.ui.navigation.viewport == ViewportMode::Focus
        && app.ui.navigation.pane == Pane::Trajectory
    {
        if trajectory::handle(app, k) {
            return;
        }
        if app.ui.navigation.pane != Pane::Trajectory {
            // The key closed the pane (an ordinary character), which also
            // unfolded the viewport: it goes on to the editor, which is on
            // screen by now.
            input::handle_input(app, k);
            return;
        }
    }
    if app.ui.navigation.viewport == ViewportMode::Focus {
        handle_focus(app, k);
        return;
    }
    // Esc while a run or a direct shell command is active stops it and
    // nothing else: the queue is left intact and the input draft is
    // untouched. Repeated Esc events remain idempotent abort requests instead
    // of changing meaning while the asynchronous cancellation is pending.
    // Queue recall is explicit through its strip or pane, so a delayed
    // terminal event cannot move unsent input. Panes that own Esc are gated
    // out so Esc closes the pane first.
    if (app.agent_busy() || app.shell_run_active())
        && k.code == KeyCode::Esc
        && !pane_owns_esc(app.ui.navigation.pane)
    {
        tracing::debug!("abort_run (busy, queue left intact)");
        app.abort_run();
        return;
    }
    // The @ trigger opens the skill picker when the input is empty. @ also
    // lands in the input box, and subsequent chars act as a filter query
    // (the picker stays open and narrows the list). A colon closes the
    // picker for free-form @skill:name input. Selecting from the picker
    // overwrites the input with the full @skill:name.
    if k.code == KeyCode::Char('@')
        && app.ui.input.editor.is_empty()
        && !pane_replaces_input(app.ui.navigation.pane)
    {
        app.ui.navigation.skill_picker.open = true;
        app.ui.navigation.skill_picker.sel.set(0);
        // If skills haven't been queried yet (the user hasn't opened
        // /skills), fetch them now so the picker isn't empty.
        if app.sessions.current.capabilities.skills.entries.is_empty()
            && let Some(s) = app.sessions.current.connection.as_ref()
        {
            match s.next_request_id() {
                Ok(req_id) => {
                    app.enqueue_refresh(ClientCommand::SkillsQuery { req_id });
                }
                Err(_) => app.note_request_id_exhausted(),
            }
        }
    }
    input::handle_input(app, k);
}

/// The fold chord: expand or collapse the row under the cursor. The row is
/// acted on wherever it is shown, the scroll and search views included, so
/// opening a folded block never costs the reader their place. The search box
/// is the exception: while it owns the keyboard the chord is text for the
/// box. The letter matches either case because the console reports the key
/// through a layout that can deliver the capitalized form with control held.
fn fold_chord(app: &App, k: KeyEvent) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(k.code, KeyCode::Char('o' | 'O'))
        && !app.ui.transcript_view.search_input_mode()
}

/// Keys for the startup workspace-trust card. Enter or y trusts the project
/// (persists the trust + continues); Esc or n declines (the server shuts the
/// session). Fires once at startup before any run, so the dispatch in
/// handle_working checks it before the Focus/approval gate.
pub(crate) fn handle_trust(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Up => app.set_trust_choice(TrustChoice::Accept),
        KeyCode::Down => app.set_trust_choice(TrustChoice::Exit),
        KeyCode::Enter => app.resolve_trust(app.trust_choice() == TrustChoice::Accept),
        KeyCode::Char('y') | KeyCode::Char('Y') => app.resolve_trust(true),
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => app.resolve_trust(false),
        _ => {}
    }
}

/// Expand or collapse one block. Each block owner is offered the cursor's row
/// in turn and declines a row that is not its own; with no cursor on the
/// transcript the chord takes the bottom-most toggleable block among the
/// visible rows, and only when none is visible does it fall back to the
/// tail-most block. An owner that answers for rows it does not own makes
/// every later check here unreachable.
pub(crate) fn handle_ctrl_o(app: &mut App) {
    // A pending approval card owns this chord while it is on screen: its
    // argument block is bounded so the question and the options keep their
    // rows, and this chord shows the rows the bound released. The card exists
    // only in the Working viewport, so any other viewport keeps the chord for
    // the folds it can actually show.
    if app.ui.navigation.viewport == ViewportMode::Working
        && let Some(card) = app.approval_mut()
    {
        card.expanded = !card.expanded;
        card.scroll_offset = 0;
        return;
    }
    // The question card is the other surface that bounds its rows: collapsed
    // it keeps one line per entry, and this chord shows the rest.
    if app.ui.navigation.viewport == ViewportMode::Working
        && let Some(card) = app.ask_question_mut()
    {
        card.expanded = !card.expanded;
        return;
    }
    if app.toggle_subagent_expand() {
        return;
    }
    if let Some(ri) = app.anchor_visible_row()
        && app.toggle_thinking_expand_at_row(ri)
    {
        return;
    }
    if app.toggle_focused_fold_expand() {
        return;
    }
    // A cursor on a result row expands that result before the tail-most block
    // and the checklist claim the chord. Without this, a result higher in the
    // transcript could not be opened once a checklist or a newer block was on
    // screen.
    if app.toggle_result_at_anchor() {
        return;
    }
    if app.anchor_visible_row().is_none() && app.toggle_visible_block() {
        return;
    }
    if app.toggle_tail_expand() {
        return;
    }
    // The checklist is a session-wide block the user reads whole or not at
    // all, and its collapsed form says how many rows it is hiding. It follows
    // the tail fallback so a result, a reasoning summary, or a delegation the
    // user just produced expands before the checklist does; the checklist is
    // the fallback when no tail block is on screen.
    if is_expandable(app) {
        app.sessions.current.todos.expanded = !app.sessions.current.todos.expanded;
        return;
    }
    app.toggle_focused_result_expand();
}

/// Focus mode keys: input is hidden, so only per-pane action keys (a/r/i),
/// Up/Down, PgUp to scroll while the pane on screen is not one that retracts
/// the input box, and Esc to fold to Working are accepted.
fn handle_focus(app: &mut App, k: KeyEvent) {
    match k.code {
        KeyCode::Esc => app.fold_to_working(),
        KeyCode::PageUp if !pane_replaces_input(app.ui.navigation.pane) => app.enter_scroll(),
        KeyCode::Up if pane_navigable(app) => app.navigate_pane(false),
        KeyCode::Down if pane_navigable(app) => app.navigate_pane(true),
        KeyCode::Char('a') if pane_approvable(app) => app.approve_in_pane(),
        KeyCode::Char('r') if pane_rejectable(app) => app.reject_in_pane(),
        KeyCode::Char('r') | KeyCode::Char('i') if pane_reworkable(app) => {
            app.rework_in_pane();
        }
        _ => {}
    }
}

/// Status-name edit keys (the e-to-rename flow on the /status Status tab).
mod status_name_edit;
use status_name_edit::handle_status_name_edit;

/// Session-picker keys: type to filter by sid or name, navigate the list,
/// Enter resumes the selection (in-process swap), Esc closes.
mod resume_picker;
use resume_picker::handle_resume_picker;

mod pager;

/// Approval prompt and cursor-navigation keys live in keys::approval.
mod approval;
use crate::permission_input::handle_permission_key;
#[cfg(test)]
pub(crate) use approval::approval_scope;

/// AskUserQuestion card key handlers and the /worktrees pane handler, split out
/// to keep this module under the file-size gate.
mod ask_question;
mod lsp_pane;
mod mcp_pane;
mod sandbox_pane;
mod trajectory;
mod worktree_pane;

#[cfg(test)]
mod tests;
