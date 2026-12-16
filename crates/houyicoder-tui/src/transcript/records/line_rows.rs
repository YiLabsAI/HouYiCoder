//! Width-aware row text for notices and tool call chips. The row layer and
//! the count path read these so a wrapped or truncated row is measured the
//! same way it is drawn.

use super::TranscriptLine;
use super::capitalize;
use super::recap_marker;
use crate::brief::collapse_call_arg;
use crate::brief::tool_brief_is_preview;
use crate::view::line_wrap::truncate_width;
use crate::view::line_wrap::wrap_plain_block;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use unicode_width::UnicodeWidthStr;

impl TranscriptLine {
    /// The rows a recap notice draws, or None for a line that is not one. The
    /// marker leads the first row and every continuation hangs under the
    /// summary text, so a summary longer than the pane reads as one sentence
    /// rather than as a stack of repeated markers.
    pub(crate) fn recap_rows(&self, width: u16) -> Option<Vec<String>> {
        let Self::Recap(text) = self else {
            return None;
        };
        Some(wrap_plain_block(text, recap_marker(), width, None))
    }

    /// The rows a system notice draws, or None for a line that is not one.
    /// The notice marker leads the first row and continuation rows hang at
    /// the marker's width, so a long notice reads as one indented block.
    pub(crate) fn notice_rows(&self, width: u16) -> Option<Vec<String>> {
        let Self::System(text) = self else {
            return None;
        };
        let prefix = format!("{} ", detect_glyph_set().notice_marker());
        Some(wrap_plain_block(text, &prefix, width, None))
    }

    pub(crate) fn tool_call_rows(&self, width: u16, full: bool) -> Option<Vec<String>> {
        let Self::Tool {
            name,
            status,
            invocation,
            ..
        } = self
        else {
            return None;
        };
        if name == "result" {
            return None;
        }
        let prefix = format!("{} {}(", detect_glyph_set().tool_marker(), capitalize(name));
        if full {
            if width == 0 {
                return Some(
                    format!("{prefix}{invocation})")
                        .split('\n')
                        .map(str::to_string)
                        .collect(),
                );
            }
            return Some(wrap_plain_block(
                &format!("{invocation})"),
                &prefix,
                width,
                None,
            ));
        }
        let rendered = format!("{prefix}{status})");
        if width == 0 {
            return Some(vec![rendered]);
        }
        let max_width = width as usize;
        let fixed = UnicodeWidthStr::width(prefix.as_str()) + 1;
        let row = if UnicodeWidthStr::width(rendered.as_str()) <= max_width {
            rendered
        } else if max_width > fixed {
            let source = if status.is_empty() {
                invocation
            } else {
                status
            };
            let single = collapse_call_arg(source);
            format!(
                "{prefix}{})",
                truncate_width(&single, max_width.saturating_sub(fixed))
            )
        } else {
            truncate_width(&rendered, max_width)
        };
        Some(vec![row])
    }

    /// Whether the single-line call rendering is cut short at this width,
    /// or the invocation spans multiple lines, so a standalone call row
    /// gains an expand handle (click or Ctrl+O shows the full call).
    pub(crate) fn tool_call_truncates(&self, width: u16) -> bool {
        let Self::Tool {
            name,
            tool,
            status,
            invocation,
            ..
        } = self
        else {
            return false;
        };
        if name == "result" || width == 0 {
            return false;
        }
        if invocation.contains('\n') {
            return true;
        }
        let source = if status.is_empty() {
            invocation
        } else {
            status
        };
        if tool_brief_is_preview(tool)
            && collapse_call_arg(invocation).chars().count()
                > collapse_call_arg(source).chars().count()
        {
            return true;
        }
        let prefix = format!("{} {}(", detect_glyph_set().tool_marker(), capitalize(name));
        let full = format!("{prefix}{})", collapse_call_arg(source));
        self.tool_call_rows(width, false)
            .and_then(|mut rows| rows.pop())
            .is_some_and(|row| row != full)
    }
}
