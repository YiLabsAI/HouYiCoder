//! Key routing for the active pane and input editor.
//!
//! Pane-owned keys take precedence over editor movement and global shortcuts;
//! unconsumed keys fall through to text editing.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use houyicoder_protocol::frontend::memory::MemoryToggleWhich;

use crate::input::InputMode;
use crate::state::enums::{CyclicTab, MemoryScopeTab, StatusTab};
use crate::state::{App, Pane};
use crate::view::skill_origin::display_order;

use super::approval::handle_approval;
use super::ask_question::handle_ask_question;
use super::lsp_pane;
use super::mcp_pane;
use super::pane_predicates::pane_replaces_input;
use super::sandbox_pane;
use super::trajectory;
use super::worktree_pane;
use crate::history::current_project;

mod shell;

/// Input box keys: type, send, open palette, pane shortcuts, and submit.
pub(super) fn handle_input(app: &mut App, k: KeyEvent) {
    // Any keystroke that reaches the composer edits or moves through the
    // draft, so the range a drag selected no longer describes what is there.
    app.ui.selection.input.clear();
    handle_generic_input(app, k);
}

/// Generic input handler: quit, pane shortcuts, palette, submit, etc.
#[expect(clippy::cognitive_complexity, reason = "dispatch tree")]
#[expect(clippy::too_many_lines, reason = "dispatch tree")]
fn handle_generic_input(app: &mut App, k: KeyEvent) {
    // Permission pane browsing mode (not in Add/AddDir sub-mode): swallow
    // all input. When Add is active, permission_input.is_active() returns
    // true, and the chars must reach the input editor (the user types the
    // rule spec).
    if app.ui.navigation.pane == Pane::Permission && !app.ui.panes.permission_pane.input.is_active()
    {
        return;
    }
    // Approval pending: a/r decide, Enter confirms the focus, Esc dismisses.
    // Other typing is ignored while the run is paused on the permission gate
    // (scroll/palette/search are handled earlier so they still work).
    if app.approval().is_some() {
        handle_approval(app, k);
        return;
    }
    // AskUserQuestion pending: arrows navigate options, Enter selects/toggles,
    // Esc cancels. When Other is focused, typing goes into the text input.
    if app.ask_question().is_some() {
        handle_ask_question(app, k);
        return;
    }
    // DirectShell mode owns its own keys: Tab and Right accept the ghost,
    // Enter runs the typed command, Esc clears the ghost then exits the mode,
    // Backspace on an empty draft exits, and typing refreshes the ghost. The
    // pane-specific arms below never run while the composer is in this mode.
    if app.ui.input.mode == InputMode::DirectShell {
        shell::handle_direct_shell(app, k);
        return;
    }
    if app.ui.navigation.pane == Pane::Memory && app.ui.panes.memory.detail().is_some() {
        match k.code {
            KeyCode::Esc => {
                app.ui.panes.memory.close_detail();
            }
            KeyCode::Up => app.ui.panes.memory.scroll_detail(-1),
            KeyCode::Down => app.ui.panes.memory.scroll_detail(1),
            KeyCode::PageUp => app.ui.panes.memory.scroll_detail(-10),
            KeyCode::PageDown => app.ui.panes.memory.scroll_detail(10),
            _ => {}
        }
        return;
    }
    // The /skills detail owns Esc, the scroll keys, and the disable toggle.
    // The list stays behind it, so Esc returns to the list rather than
    // leaving the pane.
    if app.ui.navigation.pane == Pane::Skills && app.ui.panes.skills_pane.detail().is_some() {
        match k.code {
            KeyCode::Esc => app.ui.panes.skills_pane.close_detail(),
            KeyCode::Up => app.ui.panes.skills_pane.scroll_detail(-1),
            KeyCode::Down => app.ui.panes.skills_pane.scroll_detail(1),
            KeyCode::PageUp => app.ui.panes.skills_pane.scroll_detail(-10),
            KeyCode::PageDown => app.ui.panes.skills_pane.scroll_detail(10),
            KeyCode::Char('t') => app.toggle_skill_at_cursor(),
            _ => {}
        }
        return;
    }
    // The /agents detail owns Esc and the scroll keys, on the same grammar as
    // the /skills detail. The list stays behind it, so Esc returns to the list
    // rather than leaving the pane.
    if app.ui.navigation.pane == Pane::Agents && app.ui.panes.agents_pane.detail().is_some() {
        match k.code {
            KeyCode::Esc => app.ui.panes.agents_pane.close_detail(),
            KeyCode::Up => app.ui.panes.agents_pane.scroll_detail(-1),
            KeyCode::Down => app.ui.panes.agents_pane.scroll_detail(1),
            KeyCode::PageUp => app.ui.panes.agents_pane.scroll_detail(-10),
            KeyCode::PageDown => app.ui.panes.agents_pane.scroll_detail(10),
            KeyCode::Enter | KeyCode::Char('t') => app.open_agent_transcript(),
            _ => {}
        }
        return;
    }
    // The /tasks detail owns Esc, the scroll keys, and the kill key, on the
    // same grammar as the /skills detail. The list stays behind it, so Esc
    // returns to the list rather than leaving the pane.
    if app.ui.navigation.pane == Pane::Tasks && app.ui.panes.tasks_pane.detail().is_some() {
        match k.code {
            KeyCode::Esc => app.ui.panes.tasks_pane.close_detail(),
            KeyCode::Up => app.ui.panes.tasks_pane.scroll_detail(-1),
            KeyCode::Down => app.ui.panes.tasks_pane.scroll_detail(1),
            KeyCode::PageUp => app.ui.panes.tasks_pane.scroll_detail(-10),
            KeyCode::PageDown => app.ui.panes.tasks_pane.scroll_detail(10),
            KeyCode::Char('s') => app.kill_selected_task(),
            KeyCode::Char('b') => app.detach_selected_task(),
            _ => {}
        }
        return;
    }
    if app.ui.navigation.pane == Pane::Trajectory && trajectory::handle(app, k) {
        return;
    }
    match k.code {
        // In the /status pane, Tab cycles the sub-tab (Status, Config, Usage)
        // instead of the whole pane (the pane owns its tab bar). Landing on
        // Config puts the cursor on its first row: the tab is a list the keys
        // act on, and a list with no cursor has nothing for Enter to change.
        KeyCode::Tab if app.ui.navigation.pane == Pane::Status => {
            app.ui.navigation.status_pane.tab = app.ui.navigation.status_pane.tab.next();
            app.sync_config_cursor();
        }
        KeyCode::Tab
            if app.ui.navigation.pane == Pane::Memory && app.ui.input.editor.is_empty() =>
        {
            app.cycle_memory_scope()
        }
        // On the /status Status tab, the e key opens the inline session-name
        // editor (houyi makes the session name
        // inline-editable rather than a rename command). Gated on the Status tab and an empty input box so
        // the palette-style input path stays the fallback elsewhere.
        KeyCode::Char('e')
            if app.ui.navigation.pane == Pane::Status
                && app.ui.navigation.status_pane.tab == StatusTab::Status
                && app.ui.navigation.status_pane.name_edit.is_none()
                && app.ui.input.editor.is_empty() =>
        {
            app.enter_status_name_edit();
        }
        KeyCode::Tab if app.ui.navigation.pane == Pane::Model => app.cycle_model_setting(),
        // /memory pane: Up/Down move the cursor, d forgets the row under it,
        // enter shows the body, Left/Right cycle the storage-scope filter,
        // Esc clears the text filter (else leaves). Gated on the pane so the
        // keys keep their normal meaning elsewhere. Left/Right match the
        // /permissions pane's tab switching; Shift+Tab stays the global
        // mode cycle instead of being shadowed by this pane.
        KeyCode::Left
            if app.ui.navigation.pane == Pane::Memory && app.ui.input.editor.is_empty() =>
        {
            app.cycle_memory_scope_prev()
        }
        KeyCode::Right
            if app.ui.navigation.pane == Pane::Memory && app.ui.input.editor.is_empty() =>
        {
            app.cycle_memory_scope()
        }
        KeyCode::Up if app.ui.navigation.pane == Pane::Memory => app.move_memory_cursor(-1),
        KeyCode::Down if app.ui.navigation.pane == Pane::Memory => app.move_memory_cursor(1),
        // The /agents list: the same arrows and Enter as the /skills list. The
        // pane cursor walks every rendered row, so Enter reaches the row that
        // is highlighted rather than a selection made on another view.
        KeyCode::Up if app.ui.navigation.pane == Pane::Agents => app.move_agents_cursor(-1),
        KeyCode::Down if app.ui.navigation.pane == Pane::Agents => app.move_agents_cursor(1),
        KeyCode::Enter
            if app.ui.navigation.pane == Pane::Agents && app.ui.input.editor.is_empty() =>
        {
            app.open_agent_row();
        }
        KeyCode::Char('t')
            if app.ui.navigation.pane == Pane::Agents && app.ui.input.editor.is_empty() =>
        {
            app.open_agent_transcript();
        }
        // The action keys act on the highlighted running child, the same keys
        // the focused footer strip uses. A letter reaches here only with an
        // empty box and no modifier chord, so neither a draft nor Ctrl+K's
        // kill-to-line-end is read as a child action.
        KeyCode::Char('b')
            if app.ui.navigation.pane == Pane::Agents
                && app.ui.input.editor.is_empty()
                && k.modifiers.is_empty() =>
        {
            app.background_agent_row();
        }
        KeyCode::Char('s')
            if app.ui.navigation.pane == Pane::Agents
                && app.ui.input.editor.is_empty()
                && k.modifiers.is_empty() =>
        {
            app.kill_agent_row();
        }
        // Shift+Tab moves the /model pane's setting focus (the pane owns Tab while
        // it is on top); everywhere else it cycles the permission mode:
        // default, auto, bypass, default.
        KeyCode::BackTab if app.ui.navigation.pane == Pane::Model => app.cycle_model_setting(),
        KeyCode::BackTab => app.tab_cycle_mode(),
        KeyCode::Char('a')
            if app.ui.navigation.pane == Pane::Memory && app.ui.input.editor.is_empty() =>
        {
            app.toggle_memory_setting(MemoryToggleWhich::Auto)
        }
        KeyCode::Char('c')
            if app.ui.navigation.pane == Pane::Memory && app.ui.input.editor.is_empty() =>
        {
            app.toggle_memory_setting(MemoryToggleWhich::Dream)
        }
        KeyCode::Char('d')
            if app.ui.navigation.pane == Pane::Memory && app.ui.input.editor.is_empty() =>
        {
            app.forget_memory_at_cursor()
        }
        KeyCode::Char('r')
            if app.ui.navigation.pane == Pane::Memory
                && app.ui.panes.memory.scope() == MemoryScopeTab::Archived
                && app.ui.input.editor.is_empty() =>
        {
            app.restore_memory_at_cursor()
        }
        KeyCode::Enter
            if app.ui.navigation.pane == Pane::Memory && app.ui.input.editor.is_empty() =>
        {
            app.show_memory_at_cursor()
        }
        KeyCode::Esc
            if app.ui.navigation.pane == Pane::Memory && app.ui.panes.memory.searching() =>
        {
            app.ui.panes.memory.clear_search();
        }
        KeyCode::Esc if app.ui.navigation.pane == Pane::Memory => {
            app.ui.navigation.pane = Pane::Transcript;
        }
        // /worktrees pane: delegated to keys/worktree_pane.rs.
        _ if app.ui.navigation.pane == Pane::Worktree && worktree_pane::handle(app, k) => {}
        // /sandbox pane: delegated to keys/sandbox_pane.rs.
        _ if app.ui.navigation.pane == Pane::Sandbox && sandbox_pane::handle(app, k) => {}
        // /mcp pane: delegated to keys/mcp_pane.rs.
        _ if app.ui.navigation.pane == Pane::Mcp && mcp_pane::handle(app, k) => {}
        // /lsp pane: delegated to keys/lsp_pane.rs.
        _ if app.ui.navigation.pane == Pane::Lsp && lsp_pane::handle(app, k) => {}
        // /status pane: Left/Right (or Tab) cycle the sub-tab (Status,
        // Config, Usage), Esc dismisses back to the transcript. A
        // Settings-modal-style tabbed status.
        KeyCode::Left if app.ui.navigation.pane == Pane::Status => {
            app.ui.navigation.status_pane.tab = app.ui.navigation.status_pane.tab.prev();
            app.sync_config_cursor();
        }
        KeyCode::Right if app.ui.navigation.pane == Pane::Status => {
            app.ui.navigation.status_pane.tab = app.ui.navigation.status_pane.tab.next();
            app.sync_config_cursor();
        }
        // The Config tab is a list: Up/Down move its cursor and Enter acts on
        // the row. Status and Usage are reading surfaces with no cursor, so
        // the arrows keep their tab meaning there.
        KeyCode::Up
            if app.ui.navigation.pane == Pane::Status
                && app.ui.navigation.status_pane.tab == StatusTab::Config =>
        {
            app.move_config_cursor(-1)
        }
        KeyCode::Down
            if app.ui.navigation.pane == Pane::Status
                && app.ui.navigation.status_pane.tab == StatusTab::Config =>
        {
            app.move_config_cursor(1)
        }
        KeyCode::Enter
            if app.ui.navigation.pane == Pane::Status
                && app.ui.navigation.status_pane.tab == StatusTab::Config =>
        {
            app.activate_config_row()
        }
        KeyCode::Esc if app.ui.navigation.pane == Pane::Status => {
            app.ui.navigation.pane = Pane::Transcript;
        }
        // /model pane: Up/Down move the model focus, Tab switches the setting
        // focus, Left/Right adjust the focused setting, Enter commits the
        // draft, Esc discards it. Tab is taken by the pane (the global Tab
        // cycles panes elsewhere), and Shift+Tab moves the setting focus here
        // rather than cycling the permission mode.
        KeyCode::Down if app.ui.navigation.pane == Pane::Model => app.move_model_focus(1),
        KeyCode::Up if app.ui.navigation.pane == Pane::Model => app.move_model_focus(-1),
        KeyCode::Left if app.ui.navigation.pane == Pane::Model => app.adjust_model_setting(false),
        KeyCode::Right if app.ui.navigation.pane == Pane::Model => app.adjust_model_setting(true),
        KeyCode::Enter
            if app.ui.navigation.pane == Pane::Model && app.ui.input.editor.is_empty() =>
        {
            app.commit_model_pick();
        }
        KeyCode::Esc if app.ui.navigation.pane == Pane::Model => {
            app.discard_model_pick();
        }
        // The /skills list view. The open detail is handled above, so these
        // arms only see the list.
        KeyCode::Esc if app.ui.navigation.pane == Pane::Skills => {
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Up if app.ui.navigation.pane == Pane::Skills => {
            app.ui.panes.skills_pane.move_cursor(
                -1,
                display_order(&app.sessions.current.capabilities.skills.entries).len(),
            );
        }
        KeyCode::Down if app.ui.navigation.pane == Pane::Skills => {
            app.ui.panes.skills_pane.move_cursor(
                1,
                display_order(&app.sessions.current.capabilities.skills.entries).len(),
            );
        }
        KeyCode::Enter if app.ui.navigation.pane == Pane::Skills => {
            app.open_skill_detail();
        }
        // The /tasks list. Esc leaves the pane, Up/Down select, Enter opens
        // the selected task's detail, and s stops it.
        KeyCode::Esc if app.ui.navigation.pane == Pane::Tasks => {
            app.close_tasks_pane();
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Up if app.ui.navigation.pane == Pane::Tasks => app.move_tasks_cursor(-1),
        KeyCode::Down if app.ui.navigation.pane == Pane::Tasks => app.move_tasks_cursor(1),
        KeyCode::Enter if app.ui.navigation.pane == Pane::Tasks => app.open_task_detail(),
        KeyCode::Char('s') if app.ui.navigation.pane == Pane::Tasks => app.kill_selected_task(),
        KeyCode::Char('b') if app.ui.navigation.pane == Pane::Tasks => app.detach_selected_task(),
        // /agents pane: same close-to-transcript as the other slash panes.
        // Without this arm the key fell through to the recall/abort arms --
        // while agents ran, Esc interrupted the parent run.
        KeyCode::Esc if app.ui.navigation.pane == Pane::Agents => {
            app.ui.navigation.pane = Pane::Transcript;
        }
        // Queue pane: Up/Down navigate, Enter recalls the selected item,
        // R recalls all, d deletes the selected item, Esc closes.
        KeyCode::Esc if app.ui.navigation.pane == Pane::Queue => {
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Esc if app.ui.navigation.pane == Pane::Tools => {
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Up if app.ui.navigation.pane == Pane::Queue => {
            app.ui.input.queue.move_cursor(-1);
        }
        KeyCode::Down if app.ui.navigation.pane == Pane::Queue => {
            app.ui.input.queue.move_cursor(1);
        }
        KeyCode::Enter if app.ui.navigation.pane == Pane::Queue => {
            app.recall_queued_at_cursor();
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Char('R') if app.ui.navigation.pane == Pane::Queue => {
            app.pop_queued_to_input();
            app.ui.navigation.pane = Pane::Transcript;
        }
        KeyCode::Char('d') if app.ui.navigation.pane == Pane::Queue => {
            app.delete_queued_at_cursor();
        }
        KeyCode::Esc if app.ui.navigation.pane == Pane::Hooks => {
            if app.ui.panes.hooks_pane.level.get() > 0 {
                app.ui.panes.hooks_pane.level.set(0);
            } else {
                app.ui.navigation.pane = Pane::Transcript;
            }
        }
        KeyCode::Up
            if app.ui.navigation.pane == Pane::Hooks
                && app.ui.panes.hooks_pane.level.get() == 0 =>
        {
            let cur = app.ui.panes.hooks_pane.sel.get();
            app.ui.panes.hooks_pane.sel.set(cur.saturating_sub(1));
        }
        KeyCode::Down
            if app.ui.navigation.pane == Pane::Hooks
                && app.ui.panes.hooks_pane.level.get() == 0 =>
        {
            let len = app
                .sessions
                .current
                .capabilities
                .hooks
                .entries
                .iter()
                .filter(|h| h.source == "framework")
                .count();
            let next = app.ui.panes.hooks_pane.sel.get() + 1;
            app.ui
                .panes
                .hooks_pane
                .sel
                .set(next.min(len.saturating_sub(1)));
        }
        KeyCode::Enter
            if app.ui.navigation.pane == Pane::Hooks
                && app.ui.panes.hooks_pane.level.get() == 0 =>
        {
            app.ui.panes.hooks_pane.level.set(1);
        }
        // A pane that retracts the input box owns the screen: an unbound key
        // there stays inert instead of entering scroll mode, opening another
        // pane, or editing a hidden draft.
        _ if pane_replaces_input(app.ui.navigation.pane) => {}
        // '/' opens the slash palette only when no typed permission sub-mode
        // (add rule / add directory) is active; an AddDir path typically
        // starts with '/', and the leading slash must land in the input box,
        // not snap to the palette. The other sub-modes own their keys
        // (handle_permission_key consumes them) so they never reach here.
        KeyCode::Char('/')
            if app.ui.input.editor.is_empty()
                && !app.ui.panes.permission_pane.input.is_active() =>
        {
            app.open_palette()
        }
        // '@' is handled in handle_working (keys.rs) before this function:
        // it opens the picker and falls through so @ lands in the input box
        // via the generic Char(c) arm below. Free-form @skill:name typing
        // works because the next char closes the picker and appends.
        KeyCode::Enter => {
            // Drilling into a child is the strip's Enter, not this one. Here
            // Enter always sends what is in the box: a user who pressed Enter
            // while writing meant to send, and guessing otherwise from the
            // draft being empty sent the wrong thing the moment a draft
            // existed.
            if app.ui.teammate_view.is_none() && app.ui.input.editor.is_empty() {
                // The transcript's own Subagent line stays reachable from an
                // empty box, which is where the user reads it.
                if app.enter_teammate_view() {
                    return;
                }
            }
            app.submit_input()
        }
        KeyCode::PageUp => {
            // Enter Scroll mode without paging: the first PgUp from Working
            // mode switches to the full-screen transcript so the render can
            // publish the Scroll-mode cap (larger than Working's). Subsequent
            // PgUps in Scroll mode page with the correct cap. Paging here
            // with the stale Working cap set the offset too high, pushing the
            // block entirely above the visible window.
            app.enter_scroll();
        }
        KeyCode::PageDown => app.scroll_transcript_down(),
        // Ctrl+End always re-follows the tail, even mid-edit, so the user can
        // jump to the newest content without submitting or clearing input.
        KeyCode::End if k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.scroll_transcript_follow_tail();
        }
        KeyCode::End if app.ui.input.editor.is_empty() => app.scroll_transcript_follow_tail(),
        // Cursor movement within the (possibly wrapped) input. Home/End and
        // Ctrl+A/E operate on the visual wrapped line (readline semantics),
        // not the whole text; double-press Home walks up wrapped lines.
        // Up/Down use the wrap column count stashed by the draw pass.
        KeyCode::Left => app.ui.input.editor.move_left(),
        KeyCode::Right => app.ui.input.editor.move_right(),
        KeyCode::Up => {
            if !app
                .ui
                .input
                .editor
                .move_up(app.ui.frame.feedback.terminal_cols.get())
            {
                let project = current_project();
                let session_key = app.sessions.current.identity.session_id.to_string();
                app.ui
                    .input
                    .history
                    .up(&mut app.ui.input.editor, &project, &session_key);
            }
        }
        KeyCode::Down => {
            if app
                .ui
                .input
                .editor
                .move_down(app.ui.frame.feedback.terminal_cols.get())
            {
                return;
            }
            // The caret is on the last line. The child strip is drawn ABOVE
            // the input box, so Down must not reach it: a key that moves down
            // and lands on a row higher on screen inverts the spatial
            // direction, and it also takes the history key. The strip is
            // entered with Shift+Up/Down, which is the pair that exists for
            // exactly this.
            // An empty input on its last line has no history to walk down to,
            // so Down opens the background-command pane there instead. A
            // session that started none keeps Down as a no-op rather than
            // opening an empty pane.
            if app.ui.navigation.pane == Pane::Transcript
                && app.ui.input.editor.is_empty()
                && app
                    .sessions
                    .current
                    .capabilities
                    .tasks
                    .iter()
                    .next()
                    .is_some()
            {
                app.open_tasks_pane();
                return;
            }
            app.ui.input.history.down(&mut app.ui.input.editor);
        }
        KeyCode::Home => app
            .ui
            .input
            .editor
            .move_line_home(app.ui.frame.feedback.terminal_cols.get()),
        KeyCode::End => app
            .ui
            .input
            .editor
            .move_line_end(app.ui.frame.feedback.terminal_cols.get()),
        KeyCode::Char('a') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.ui.input.editor.move_home();
        }
        KeyCode::Char('e') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.ui.input.editor.move_end();
        }
        KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.ui
                .input
                .editor
                .kill_backward(app.ui.frame.feedback.terminal_cols.get());
        }
        // The complement of Ctrl+U: kill forward to the end of the wrapped
        // line, leaving the newline so the line shortens instead of joining
        // the next one.
        KeyCode::Char('k') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.ui
                .input
                .editor
                .kill_to_line_end(app.ui.frame.feedback.terminal_cols.get());
        }
        KeyCode::Backspace => app.ui.input.editor.pop(),
        // Only an unmodified character is text for this router. Without the
        // guard an unbound control chord reaches the chat editor as its own
        // character, so pressing a shortcut the product does not bind
        // corrupts the draft.
        KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
            app.ui.input.editor.push(c);
            // A leading dollar plus a space enters DirectShell mode and
            // consumes the prefix; a dollar followed by anything else stays
            // Chat, so variables and numbers do not false-trigger.
            app.ui.input.recompute_mode();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests;
