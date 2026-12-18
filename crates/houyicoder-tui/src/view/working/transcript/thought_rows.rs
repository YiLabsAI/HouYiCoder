//! The receipt row for a ThoughtFor line and the expanded reasoning rows
//! under it. The receipt stays on one row at every width, dropping its finish
//! time and working-time segments before it falls back to a safe truncation.

use crate::records::{DONE_SEGMENT, TranscriptLine, WORKED_SEGMENT};
use crate::rows::row_set::{Row, RowSet};
use crate::selection::RowRole;
use crate::state::App;
use crate::toggle_hint::ToggleHint;
use crate::transcript::parked_view_states::thought_block_key;
use crate::view::line_wrap::fit_line_with_suffix;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use unicode_width::UnicodeWidthStr;

/// Emit the reasoning row for a ThoughtFor line and, when the reasoning is
/// expanded, its text below. Inside a delegation the row is shown but not
/// operated: no hint and no turn id, so the enclosing block stays the only
/// thing the next toggle acts on.
pub(super) fn push_thought_rows(
    line: &TranscriptLine,
    grp_key: &Option<String>,
    width: u16,
    app: &App,
    sink: &mut RowSet,
) {
    let TranscriptLine::ThoughtFor {
        reasoning, turn_id, ..
    } = line
    else {
        return;
    };
    let expanded = app.ui.transcript_view.expanded.thinking.contains(turn_id) || app.ui.verbose;
    let hint = match reasoning {
        Some(_) if sink.in_subagent() => None,
        Some(_) if expanded => Some(ToggleHint::Collapse),
        Some(_) => Some(ToggleHint::Expand),
        None => None,
    };
    let base = line.thought_row_text(None).unwrap_or_default();
    let prefix = format!("{} ", detect_glyph_set().notice_marker());
    let mut body = base
        .strip_prefix(&prefix)
        .unwrap_or(base.as_str())
        .to_string();
    let suffix = hint.map(ToggleHint::suffix).unwrap_or("");
    if width > 0 {
        let fits = |body: &str| {
            UnicodeWidthStr::width(prefix.as_str())
                + UnicodeWidthStr::width(body)
                + UnicodeWidthStr::width(suffix)
                <= width as usize
        };
        if !fits(&body) {
            let stripped = body
                .split_once(DONE_SEGMENT)
                .map(|(head, _)| head.to_string());
            if let Some(head) = stripped {
                body = head;
            }
        }
        if !fits(&body) {
            let stripped = body
                .split_once(WORKED_SEGMENT)
                .map(|(head, _)| head.to_string());
            if let Some(head) = stripped {
                body = head;
            }
        }
    }
    let row_text = fit_line_with_suffix(&prefix, &body, suffix, width);
    // The handle is the row's toggle identity: it is published exactly when
    // the row offers a toggle, so a click consults the row the draw produced
    // instead of re-deriving the row's shape from its text.
    let handle = hint.map(|_| turn_id.clone());
    // An expanded reasoning block carries its own group key so the whole
    // block shades and a click on any body row closes it; inside an
    // enclosing block the enclosing key already names the open region.
    let block_group = grp_key
        .clone()
        .or_else(|| (expanded && reasoning.is_some()).then(|| thought_block_key(turn_id)));
    sink.push(
        Row::new(RowRole::System, row_text)
            .group(block_group.clone())
            .turn_id(handle),
    );
    if let Some(r) = reasoning
        && expanded
    {
        for rline in app.ui.renderer.lines.borrow_mut().thought_rows(r, width) {
            sink.push(Row::new(RowRole::System, rline).group(block_group.clone()));
        }
    }
}
