//! How the turn's summary rows read: the thought row's label and the plain
//! completion row a long turn draws under it.

use houyicoder_platform::clock::clock_label;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

use super::TranscriptLine;
use crate::toggle_hint::ToggleHint;
use crate::view::relative_time::turn_span_label;

/// The turn length from which a completed turn draws its own row. Below it
/// the thought row already says everything a reader needs; above it the turn
/// ran long enough that its total and finishing time are worth a line.
const LONG_TURN_MS: u64 = 30_000;

impl TranscriptLine {
    /// The thought-row label for a given expand affordance, built here so the
    /// flat render, the search text, and the row emitter agree on the index.
    /// hint is the toggle the caller offers, None when nothing can expand or
    /// an enclosing block owns it. None for any other line.
    pub(crate) fn thought_row_text(&self, hint: Option<ToggleHint>) -> Option<String> {
        let Self::ThoughtFor {
            ms, tool_summary, ..
        } = self
        else {
            return None;
        };
        let mut text = match ms {
            Some(ms) => format!("Thought for {}", turn_span_label(*ms)),
            None => "Thought".to_string(),
        };
        if let Some(summary) = tool_summary {
            text.push_str(", ");
            text.push_str(summary);
        }
        if let Some(action) = hint {
            text.push_str(action.suffix());
        }
        Some(format!("{} {text}", detect_glyph_set().notice_marker()))
    }

    /// The completion row a long turn draws under its thought row, or None
    /// when the turn was short or its duration was not recorded. It is a
    /// plain system line: it carries no expand affordance, so the row above it
    /// keeps the chord.
    pub(crate) fn completion_row_text(&self) -> Option<String> {
        let Self::ThoughtFor {
            turn_ms,
            completed_at_ms,
            ..
        } = self
        else {
            return None;
        };
        let span = turn_ms.filter(|ms| *ms >= LONG_TURN_MS)?;
        let mut text = format!("Worked for {}", turn_span_label(span));
        if let Some(label) = completed_at_ms.and_then(clock_label) {
            text.push_str(&format!(" \u{00b7} done {label}"));
        }
        Some(format!("{} {text}", detect_glyph_set().notice_marker()))
    }
}
