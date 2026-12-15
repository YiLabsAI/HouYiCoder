//! The reasoning row for a ThoughtFor line and the optional expanded text
//! under it. The row's label fits the pane while keeping its toggle hint.

use crate::records::TranscriptLine;
use crate::rows::row_set::{Row, RowSet};
use crate::selection::TAG_SYSTEM;
use crate::state::App;
use crate::toggle_hint::ToggleHint;
use crate::view::line_wrap::fit_line_with_suffix;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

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
    let body = base.strip_prefix(&prefix).unwrap_or(base.as_str());
    let suffix = hint.map(ToggleHint::suffix).unwrap_or("");
    let row_text = fit_line_with_suffix(&prefix, body, suffix, width);
    let completion = line.completion_row_text();
    // The handle is the row's toggle identity: it is published exactly when
    // the row offers a toggle, so a click consults the row the draw produced
    // instead of re-deriving the row's shape from its text.
    let handle = hint.map(|_| turn_id.clone());
    sink.push(
        Row::new(TAG_SYSTEM, row_text)
            .group(grp_key.clone())
            .turn_id(handle),
    );
    // The completion row sits directly under the row it completes, before any
    // expanded reasoning: it is a system line with no toggle of its own, so
    // Ctrl+O still targets the thought row above it.
    if let Some(completion) = completion {
        sink.push(Row::new(TAG_SYSTEM, completion).group(grp_key.clone()));
    }
    if let Some(r) = reasoning
        && expanded
    {
        for rline in app.ui.renderer.lines.borrow_mut().thought_rows(r, width) {
            sink.push(Row::new(TAG_SYSTEM, rline).group(grp_key.clone()));
        }
    }
}
