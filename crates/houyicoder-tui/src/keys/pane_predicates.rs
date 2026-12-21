//! Pane-state predicate helpers for the key handlers, split from keys.rs so
//! that file stays under the file-size gate. Each predicate is a pure read
//! over App state, and the key handlers gate shortcut arms on them.

use crate::state::{App, Pane, Screen, ViewportMode};

/// Panes that own Esc for their own close or back navigation: Esc there must
/// close or back the pane, not reach the run interrupt or the queue recall.
/// A single predicate shared by both Esc arms so the two cannot drift apart
/// (a copied list is how Pane::Trajectory fell out of one arm and stayed in
/// none).
pub(crate) fn pane_owns_esc(pane: Pane) -> bool {
    pane_replaces_input(pane)
}

/// The panes that stand in for the interaction surface: the input box and the
/// status row retract, Esc closes them, and the typing keys must not reach a
/// box that is not on screen.
///
/// One list, because six hand-copied copies of it drifted apart three times.
/// The failures were not symmetric: a pane missing from the Esc list had its
/// key stolen by the abort arm, so Esc interrupted the running agent; a pane
/// missing from the typing lists took characters into a hidden box, and the
/// resulting non-empty input silently disabled the pane's own Enter. Adding a
/// pane to one list and not the others is how both were built.
///
pub(crate) fn pane_replaces_input(pane: Pane) -> bool {
    matches!(
        pane,
        Pane::Model
            | Pane::Hooks
            | Pane::Status
            | Pane::Tools
            | Pane::Memory
            | Pane::Worktree
            | Pane::Sandbox
            | Pane::Trajectory
            | Pane::Resume
            | Pane::Skills
            | Pane::Tasks
            | Pane::Mcp
            | Pane::Lsp
            | Pane::Agents
            | Pane::Queue
    )
}

/// True when the keyboard currently types into a text field or the composer,
/// so a held character repeats and its editing keys keep repeating.
///
/// One predicate for every text field: the key filter reads it to decide
/// whether a repeat types, and a field missing from the list silently loses
/// its key repeat. The teammate view keeps the composer, so it counts as
/// typing.
pub(crate) fn types_text(app: &App) -> bool {
    // A decision card owns the keyboard: only the question's Other row is a
    // text field there, and a letter on the option list is a shortcut or
    // nothing at all.
    if app.pending_trust().is_some() || app.approval().is_some() {
        return false;
    }
    if let Some(question) = app.ask_question() {
        return question.cursor_on_other();
    }
    app.ui.navigation.palette.open
        || app.ui.navigation.resume_picker.open
        || app.ui.navigation.skill_picker.open
        || app.ui.transcript_view.search_input_mode()
        || app.ui.navigation.status_pane.name_edit.is_some()
        || app.ui.panes.permission_pane.input.is_active()
        // The /memory pane keeps its text filter in the input box: while the
        // box holds text the letters edit the filter, and only an empty box
        // makes them pane shortcuts. A held letter must type into that filter.
        || (app.ui.navigation.pane == Pane::Memory && !app.ui.input.editor.is_empty())
        || (app.ui.navigation.screen == Screen::Working
            && app.ui.navigation.viewport == ViewportMode::Working
            && app.ui.navigation.pane == Pane::Transcript)
}

/// True when the plain-letter child actions (kill, background, confirm kill
/// all) have a running child to act on and the strip holds the keyboard. A
/// held action key must fire once, so the key filter refuses its repeat under
/// this state rather than killing one child after another.
///
/// The focus test is what keeps the first typed letter out of the actions:
/// a fleet with any running child keeps a selection (the strip marks it), and
/// without this guard a user typing a draft that starts with b or k would
/// stop a child instead of entering the letter. The strip takes the keyboard
/// only once the user moves into it with shift+up/down.
pub(crate) fn child_action_pending(app: &App) -> bool {
    app.ui.navigation.pane == Pane::Transcript
        && app.ui.navigation.viewport == ViewportMode::Working
        && app.ui.input.editor.is_empty()
        && app.ui.teammate_view.is_none()
        && app.ui.panes.fleet.is_focused()
        && app
            .sessions
            .current
            .capabilities
            .fleet
            .entries
            .iter()
            .any(|entry| entry.outcome.is_none())
}
