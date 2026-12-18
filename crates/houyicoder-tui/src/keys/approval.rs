//! Tool-approval key handling: cursor navigation helpers and the approval
//! prompt key handler. Split from the keys root so that module stays a thin
//! working-surface dispatcher. See keys::handle_working for the dispatch.

use crossterm::event::{KeyCode, KeyEvent};

use crate::records::APPROVAL_OPTIONS;
use crate::records::Approval;
use crate::state::App;
use crate::view::approval::{ScrollDirection, scroll_args};
use houyicoder_protocol::acp_wire::PermissionOptionKind;
use houyicoder_protocol::frontend::run::{ApprovalDecision, ApprovalScope};

/// Display order of the three built-in approval options, the canonical
/// layout: Yes, then Yes-don't-ask, then No. The selected index
/// keeps its internal mapping (0=Yes, 1=No, 2=Yes-don't-ask); this array
/// maps display position to selected value. Used when the server sends no
/// options (the fallback built-in 3-option set).
pub(super) const APPROVAL_DISPLAY_ORDER: [usize; APPROVAL_OPTIONS] = [0, 2, 1];

/// The number of options the cursor cycles through: the server's offered
/// list when present, otherwise the built-in set (two when remember is hidden
/// for a protected-path ask, three otherwise).
pub(super) fn option_count(a: &Approval) -> usize {
    if a.options.is_empty() {
        a.visible_option_count()
    } else {
        a.options.len()
    }
}

/// The lifetime the focused approval choice asks for. The server declared one
/// on the options it offered, and that declaration is the authority: it was
/// computed from what the ask can actually install. The card built without a
/// server list falls back to the workspace lifetime for its remember option,
/// which the server then keeps no longer than its plan allows. An entitlement
/// approval writes the user grant store, so its approving choice keeps the
/// widest lifetime as well.
pub(crate) fn approval_scope(a: &Approval) -> ApprovalScope {
    if let Some(declared) = a.focused_scope() {
        return declared;
    }
    if a.focused_persists() || (a.is_entitlement() && a.focused_approves()) {
        ApprovalScope::Workspace
    } else {
        ApprovalScope::Once
    }
}

/// Advance to the next option. Wraps around. When the server sends no
/// options, uses the built-in display order (Yes, Yes-don't-ask, No);
/// when it does, cycles linearly through the dynamic list.
pub(super) fn approval_next(current: usize, count: usize) -> usize {
    if count == APPROVAL_OPTIONS {
        let pos = APPROVAL_DISPLAY_ORDER
            .iter()
            .position(|&s| s == current)
            .unwrap_or(0);
        APPROVAL_DISPLAY_ORDER[(pos + 1) % APPROVAL_DISPLAY_ORDER.len()]
    } else if count == 0 {
        0
    } else {
        (current + 1) % count
    }
}

/// Advance to the previous option. Wraps around.
pub(super) fn approval_prev(current: usize, count: usize) -> usize {
    if count == APPROVAL_OPTIONS {
        let pos = APPROVAL_DISPLAY_ORDER
            .iter()
            .position(|&s| s == current)
            .unwrap_or(0);
        APPROVAL_DISPLAY_ORDER
            [(pos + APPROVAL_DISPLAY_ORDER.len() - 1) % APPROVAL_DISPLAY_ORDER.len()]
    } else if count == 0 {
        0
    } else {
        (current + count - 1) % count
    }
}

/// Tool-approval prompt keys: navigate three options, confirm, or dismiss.
/// The prompt renders inline at the transcript tail (see working::draw_transcript).
/// One-at-a-time: Enter sends a single approve/reject decision for the
/// current call_id; Esc rejects only the current one. The core applies the
/// single decision and re-interrupts for the next pending approval, so the
/// next card appears automatically. This is not a reject-all flow.
pub(super) fn handle_approval(app: &mut App, k: KeyEvent) {
    // Page keys move the expanded argument window; they never change the
    // selected option, which stays on Up/Down and the number keys.
    if matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) {
        let direction = if k.code == KeyCode::PageUp {
            ScrollDirection::Up
        } else {
            ScrollDirection::Down
        };
        let (width, slot, terminal_h) = {
            let layout = &app.ui.frame.layout;
            let rect = layout.approval_rect.get();
            (
                rect.width,
                rect.height.max(1),
                app.ui.frame.feedback.terminal_rows.get(),
            )
        };
        if let Some(a) = app.approval_mut() {
            a.cancel_auto_approve();
            scroll_args(a, width, slot, terminal_h, direction);
        }
        return;
    }
    let Some(a) = app.approval_mut() else {
        return;
    };
    // One key touch cancels the auto-approve countdown: the user took manual
    // control, so the card waits for their Enter or Esc. Enter and Esc resolve
    // the card regardless, so cancelling first is harmless.
    if !matches!(k.code, KeyCode::Enter | KeyCode::Esc) {
        a.cancel_auto_approve();
    }
    match k.code {
        // 1=Yes, 2=Yes-don't-ask, 3=No. a/r pin approve/reject. When the
        // card is two-option (protected-path or entitlement), '2' selects
        // No and '3' is a no-op so the user cannot reach a hidden choice.
        KeyCode::Char('1') | KeyCode::Char('a') => a.selected = 0,
        KeyCode::Char('2') => a.selected = if a.two_option_card() { 1 } else { 2 },
        KeyCode::Char('3') => {
            if !a.two_option_card() {
                a.selected = 1;
            }
        }
        // 'r' selects the reject option. The internal selected index
        // is fixed regardless of card layout: 0=Yes, 1=No, 2=Yes-don't-
        // ask. No is always index 1 — the display order array reorders
        // how options are shown, but does not change the index meaning.
        KeyCode::Char('r') => a.selected = 1,
        // Cyclic navigation through display order (Yes -> don't-ask -> No).
        KeyCode::Up | KeyCode::Left | KeyCode::Char('h') => {
            a.selected = approval_prev(a.selected, option_count(a));
        }
        KeyCode::Down | KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('d') => {
            a.selected = approval_next(a.selected, option_count(a));
        }
        KeyCode::Enter => {
            // Capture the focused verdict by identity before the mutable
            // resolve so the next popup for this tool preselects it.
            let (call_id, tool, kind, approved, scope) = {
                let a = app.approval().expect("approval present");
                (
                    a.call_id.clone(),
                    a.tool.clone(),
                    a.focused_kind(),
                    a.focused_approves(),
                    approval_scope(a),
                )
            };
            app.sessions
                .current
                .capabilities
                .permission
                .sticky_choices
                .insert(tool, kind);
            if app.sessions.current.connection.is_some() {
                // Ship the verdict over the wire as a reverse response; the
                // server drives runner.resume, records the audit event, and,
                // when the scope outlives the call, computes the bash command
                // prefix from the approval's own tool and input, and applies
                // a scoped allow rule to the gate. The prefix scoping lives
                // server-side so the TUI never imports the permission crate.
                app.resolve_current_approval(ApprovalDecision {
                    call_id,
                    approved,
                    updated_input: None,
                    scope,
                    auto: false,
                });
            } else {
                app.sessions.current.clear_prompt();
            }
        }
        KeyCode::Esc => {
            // Esc rejects ONLY the current approval; one reject verdict for
            // the current call_id. The server applies it and, if more
            // approvals remain, re-asks. This is not a reject-all. The reject
            // is recorded as a sticky reject-once so the next popup for this
            // tool preselects No.
            let (call_id, tool) = match app.approval() {
                Some(a) => (a.call_id.clone(), a.tool.clone()),
                None => return,
            };
            app.sessions
                .current
                .capabilities
                .permission
                .sticky_choices
                .insert(tool, PermissionOptionKind::RejectOnce);
            if app.sessions.current.connection.is_some() {
                app.resolve_current_approval(ApprovalDecision {
                    call_id,
                    approved: false,
                    updated_input: None,
                    scope: ApprovalScope::Once,
                    auto: false,
                });
            } else {
                app.sessions.current.clear_prompt();
            }
        }
        _ => {}
    }
}
