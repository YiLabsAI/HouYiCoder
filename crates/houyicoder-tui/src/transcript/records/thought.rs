//! How the turn's receipt row reads: the thought label, the long turn's
//! total and finish time, and the expand affordance on one line.

use houyicoder_platform::clock::clock_label;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

use super::TranscriptLine;
use crate::toggle_hint::ToggleHint;
use crate::view::relative_time::turn_span_label;

/// The turn length from which a completed turn shows its total and finish
/// time in the receipt row. Below it the thought label already says everything
/// a reader needs.
pub(crate) const LONG_TURN_MS: u64 = 30_000;

/// The separator before the finish time segment in a long turn receipt.
pub(crate) const DONE_SEGMENT: &str = " \u{00b7} done ";

/// The separator before the total working-time segment in a long turn receipt.
pub(crate) const WORKED_SEGMENT: &str = " \u{00b7} worked for ";

impl TranscriptLine {
    /// The receipt-row label for a given expand affordance, built here so the
    /// flat render, the search text, and the row emitter agree on the index.
    /// hint is the toggle the caller offers, None when nothing can expand or
    /// an enclosing block owns it. None for any other line or a short turn
    /// with neither reasoning nor measured thought time.
    pub(crate) fn thought_row_text(&self, hint: Option<ToggleHint>) -> Option<String> {
        let Self::ThoughtFor {
            ms,
            reasoning,
            turn_ms,
            completed_at_ms,
            ..
        } = self
        else {
            return None;
        };
        let has_thought = reasoning.is_some() || ms.is_some();
        let long_turn = (*turn_ms).filter(|ms| *ms >= LONG_TURN_MS);
        let mut body = if has_thought {
            match ms {
                Some(ms) => format!("Thought for {}", turn_span_label(*ms)),
                None => "Thought".to_string(),
            }
        } else if let Some(total) = long_turn {
            format!("Worked for {}", turn_span_label(total))
        } else {
            return None;
        };
        if let Some(total) = long_turn {
            if has_thought {
                body.push_str(&format!("{WORKED_SEGMENT}{}", turn_span_label(total)));
            }
            if let Some(label) = completed_at_ms.and_then(clock_label) {
                body.push_str(&format!("{DONE_SEGMENT}{label}"));
            }
        }
        if reasoning.is_some()
            && let Some(action) = hint
        {
            body.push_str(action.suffix());
        }
        Some(format!("{} {body}", detect_glyph_set().notice_marker()))
    }
}
