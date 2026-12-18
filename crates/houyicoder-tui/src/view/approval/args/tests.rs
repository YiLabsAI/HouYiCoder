//! The arguments block's row budget, toggle rows, and expanded window: what it
//! shows when the call's arguments outgrow the room the card can give them.

use crate::records::Approval;
use crate::selection::RowRole;

use houyicoder_platform::desktop::glyphs::GlyphSet;
use houyicoder_protocol::frontend::run::DelegationSource;

use super::{MAX_APPROVAL_ARGS_ROWS, header_label, height, row_cap, view};

const WIDTH: u16 = 80;

fn card(args: &str, expanded: bool, scroll_offset: u16) -> Approval {
    Approval {
        tool: "bash".into(),
        args: serde_json::to_string(&serde_json::json!({ "command": args })).unwrap(),
        expanded,
        scroll_offset,
        ..Default::default()
    }
}

/// A block taller than its budget keeps the first and the last rows and names
/// how many it released between them.
#[test]
fn test_fold_keeps_head_tail() {
    let lines: Vec<String> = (0..40).map(|i| format!("echo row-{i}")).collect();
    let a = card(&lines.join("\n"), false, 0);
    let rows = view(&a, WIDTH, 12);
    assert_eq!(rows.len(), 12);
    assert_eq!(rows[0].0, RowRole::Plain);
    assert_eq!(rows[11].0, RowRole::Plain);
    let toggle = rows
        .iter()
        .find(|(role, _)| *role == RowRole::ApprovalToggle)
        .expect("the hidden count row");
    assert!(toggle.1.to_string().contains("29 more lines"));
    assert!(
        !rows
            .iter()
            .any(|(_, line)| line.to_string().contains("echo row-20")),
        "the middle is what the fold releases"
    );
}

/// The smallest budget that still shows a row keeps the first one beside the
/// toggle row, so the user reads what the call starts with.
#[test]
fn test_fold_keeps_first_row() {
    let lines: Vec<String> = (0..5).map(|i| format!("echo row-{i}")).collect();
    let a = card(&lines.join("\n"), false, 0);
    let rows = view(&a, WIDTH, 2);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, RowRole::Plain);
    assert_eq!(rows[1].0, RowRole::ApprovalToggle);
    assert!(rows[1].1.to_string().contains("4 more lines"));
}

/// A budget of one row can hold the toggle row only, which still tells the
/// user how much the card did not show.
#[test]
fn test_fold_single_row_marker() {
    let lines: Vec<String> = (0..5).map(|i| format!("echo row-{i}")).collect();
    let a = card(&lines.join("\n"), false, 0);
    let rows = view(&a, WIDTH, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, RowRole::ApprovalToggle);
    assert!(rows[0].1.to_string().contains("5 more lines"));
}

/// A block that fits its budget is drawn whole with no toggle row.
#[test]
fn test_fold_keeps_fitting_rows() {
    let lines: Vec<String> = (0..4).map(|i| format!("echo row-{i}")).collect();
    let a = card(&lines.join("\n"), false, 0);
    assert_eq!(view(&a, WIDTH, 12).len(), 4);
    assert!(
        view(&a, WIDTH, 12)
            .iter()
            .all(|(role, _)| *role == RowRole::Plain)
    );
    assert_eq!(view(&a, WIDTH, 4).len(), 4);
    assert_eq!(height(&a, WIDTH, 12), 4);
}

/// Expanding a block that outgrows its window shows the window from the
/// clamped offset and ends on a toggle row reporting the visible span.
#[test]
fn test_expanded_window_scrolls() {
    let lines: Vec<String> = (0..20).map(|i| format!("echo item-{i}")).collect();
    let a = card(&lines.join("\n"), true, 0);
    let first = view(&a, WIDTH, 6);
    assert_eq!(first.len(), 6);
    assert!(first[0].1.to_string().contains("echo item-0"));
    let toggle = &first[5];
    assert_eq!(toggle.0, RowRole::ApprovalToggle);
    let text = toggle.1.to_string();
    assert!(text.contains("show less"), "{text}");
    assert!(text.contains("1\u{2013}5 of 20"), "{text}");
    assert!(text.contains("PgUp/PgDn scroll"), "{text}");

    let scrolled = view(&card(&lines.join("\n"), true, 3), WIDTH, 6);
    assert!(scrolled[0].1.to_string().contains("echo item-3"));
    assert!(scrolled[5].1.to_string().contains("4\u{2013}8 of 20"));

    let clamped = view(&card(&lines.join("\n"), true, 200), WIDTH, 6);
    assert!(clamped[0].1.to_string().contains("echo item-15"));
    assert!(clamped[5].1.to_string().contains("16\u{2013}20 of 20"));
    assert_eq!(height(&card(&lines.join("\n"), true, 0), WIDTH, 6), 6);
}

/// A single-row budget holds the expanded status row only: it still says the
/// block has rows, without advertising a page key that cannot move here.
#[test]
fn test_expanded_single_row_status() {
    let lines: Vec<String> = (0..5).map(|i| format!("echo row-{i}")).collect();
    let a = card(&lines.join("\n"), true, 0);
    let rows = view(&a, WIDTH, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, RowRole::ApprovalToggle);
    let text = rows[0].1.to_string();
    assert!(text.contains("show less"), "{text}");
    assert!(text.contains("0 of 5"), "{text}");
    assert!(!text.contains("PgUp/PgDn scroll"), "{text}");
    assert_eq!(height(&a, WIDTH, 1), 1);
}

/// An expanded block that fits the window is drawn whole with a show-less
/// toggle row at its end.
#[test]
fn test_expanded_fitting_shows_less() {
    let lines: Vec<String> = (0..4).map(|i| format!("echo row-{i}")).collect();
    let a = card(&lines.join("\n"), true, 0);
    let rows = view(&a, WIDTH, 12);
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4].0, RowRole::ApprovalToggle);
    assert!(rows[4].1.to_string().contains("show less"));
    assert!(!rows[4].1.to_string().contains("of"));
}

/// The cap is the fixed maximum on a tall terminal and a third of its height
/// on a short one, never zero.
#[test]
fn test_args_budget_bounds_rows() {
    assert_eq!(row_cap(120), MAX_APPROVAL_ARGS_ROWS);
    assert_eq!(row_cap(30), 10);
    assert_eq!(row_cap(6), 2);
    assert_eq!(row_cap(2), 1);
}

/// The title line takes its delegation marker and separator dot from the
/// grade it is given, so the safe grade never draws the rich glyphs.
#[test]
fn test_header_glyphs_follow_grade() {
    let a = Approval {
        tool: "bash".into(),
        delegation: Some(DelegationSource {
            child_id: "child-1".into(),
            subagent_type: "verify".into(),
        }),
        ..Default::default()
    };
    let safe = header_label(&a, GlyphSet::Safe);
    assert_eq!(safe, " @ verify (subagent) - Bash command");
    let rich = header_label(&a, GlyphSet::Rich);
    assert_eq!(rich, " \u{29c9} verify (subagent) \u{b7} Bash command");
}
