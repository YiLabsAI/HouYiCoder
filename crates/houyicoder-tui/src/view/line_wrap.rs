//! Display-width-aware soft-wrap for a single logical line, shared by the
//! transcript's three long-line content kinds (diff bodies, agent markdown,
//! bash stdout) so they wrap consistently and the count path can match the
//! render path. A presentation-layer concern, backed by unicode-width (display
//! columns, not byte/char count) + unicode-segmentation graphemes (so a
//! multi-byte token breaks on a grapheme boundary, never mid-codepoint).
//!
//! Greedy word-boundary wrap: accumulate tokens (words + the whitespace runs
//! between them, preserved) until the next token would exceed the available
//! width, then flush. A single token wider than the available width is
//! hard-broken on grapheme boundaries (no overflow). avail == 0 means "do not
//! wrap" (the pane width is unknown / too narrow) — returns the line whole so
//! the caller falls back to the terminal's truncation, never panics.

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::borrow::Cow;
use std::collections::HashSet;
use std::mem::take;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Characters a display cap keeps from the head and from the newest end of a
/// long text. The cap threshold belongs to the caller; the retention is this
/// shared shape, so no two display caps hold different amounts of the same
/// kind of content.
pub(crate) const DISPLAY_HEAD_CHARS: usize = 2_500;
pub(crate) const DISPLAY_TAIL_CHARS: usize = 2_500;

/// Clean a string for one-line display without disturbing its alignment: a tab,
/// newline, or carriage return becomes a space, and any other control character
/// is dropped. Plain spaces are kept as they are, because a cell that pads a
/// figure on the left is aligned by them. A newline is one display column to
/// the width measure but zero to the renderer, so a cell still holding one
/// measures wider than it draws and shifts every column after it; cleaning
/// before measuring keeps the two in step.
pub(crate) fn sanitize_display(text: &str) -> String {
    text.chars()
        .filter_map(|c| {
            if matches!(c, '\n' | '\r' | '\t') {
                Some(' ')
            } else if c.is_control() {
                None
            } else {
                Some(c)
            }
        })
        .collect()
}

/// Truncate a string so its display width is at most max_width columns,
/// appending an ellipsis when truncation occurs. Width-aware: a CJK
/// ideograph (width 2) is counted correctly, and the cut point never
/// lands inside a multi-byte character. max_width 0 returns empty.
///
/// This is the single shared truncation helper for the view layer. All
/// one-line previews (trajectory titles, palette help, queue items, resume
/// picker rows) route through here so no code path can panic on a
/// multi-byte boundary.
pub(crate) fn truncate_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let sanitized = sanitize_display(s);
    if sanitized.is_empty() {
        return String::new();
    }
    let total = UnicodeWidthStr::width(sanitized.as_str());
    if total <= max_width {
        return sanitized;
    }
    let ellipsis = detect_glyph_set().ellipsis();
    let ellipsis_width = UnicodeWidthStr::width(ellipsis);
    // A width narrower than the mark itself keeps as much of the mark as
    // fits, so a cut inside a very narrow column still reads as a cut and
    // never widens the row past its budget.
    if max_width <= ellipsis_width {
        let mut out = String::new();
        let mut acc = 0usize;
        for ch in ellipsis.chars() {
            let width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if acc + width > max_width {
                break;
            }
            acc += width;
            out.push(ch);
        }
        return out;
    }
    let target = max_width - ellipsis_width;
    let mut acc = 0usize;
    let mut out = String::new();
    for grapheme in sanitized.graphemes(true) {
        let width = UnicodeWidthStr::width(grapheme);
        if acc + width > target {
            break;
        }
        acc += width;
        out.push_str(grapheme);
    }
    out.push_str(ellipsis);
    out
}

/// Fit a one-line row with a leading prefix and a trailing affordance
/// suffix into a display width. When the row overflows and the body still
/// fits without the suffix, the suffix is dropped so the label stays whole;
/// when the body itself overflows, the body gives way first and a suffix
/// that fits beside the prefix stays whole. Dropping the suffix is a last
/// resort when the body and suffix cannot share the width.
pub(crate) fn fit_line_with_suffix(prefix: &str, body: &str, suffix: &str, width: u16) -> String {
    let full = format!("{prefix}{body}{suffix}");
    if width == 0 {
        return full;
    }
    let max = width as usize;
    if UnicodeWidthStr::width(full.as_str()) <= max {
        return full;
    }
    let prefix_w = UnicodeWidthStr::width(prefix);
    let body_w = UnicodeWidthStr::width(body);
    let suffix_w = UnicodeWidthStr::width(suffix);
    if prefix_w + body_w <= max {
        return format!("{prefix}{body}");
    }
    if !suffix.is_empty() && prefix_w + suffix_w < max {
        let room = max - prefix_w - suffix_w;
        return format!("{prefix}{}{suffix}", truncate_width(body, room));
    }
    truncate_width(&format!("{prefix}{body}"), max)
}

/// Truncate styled spans to a display width, keeping each span's style and
/// appending the ellipsis mark when the content is cut. Mirrors
/// truncate_width's width accounting for styled lines.
pub(crate) fn truncate_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let plain: String = spans.iter().map(|s| s.content.as_ref()).collect();
    if UnicodeWidthStr::width(plain.as_str()) <= max_width {
        return spans;
    }
    let ellipsis = detect_glyph_set().ellipsis();
    let ellipsis_width = UnicodeWidthStr::width(ellipsis);
    if max_width <= ellipsis_width {
        let mut out = String::new();
        let mut acc = 0usize;
        for ch in ellipsis.chars() {
            let width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if acc + width > max_width {
                break;
            }
            acc += width;
            out.push(ch);
        }
        let style = spans.first().map(|s| s.style).unwrap_or_default();
        return vec![Span::styled(out, style)];
    }
    let target = max_width - ellipsis_width;
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut acc = 0usize;
    let mut tail_style = spans.first().map(|s| s.style).unwrap_or_default();
    let mut done = false;
    for span in spans {
        if done {
            break;
        }
        tail_style = span.style;
        let mut kept = String::new();
        for grapheme in span.content.graphemes(true) {
            let width = UnicodeWidthStr::width(grapheme);
            if acc + width > target {
                done = true;
                break;
            }
            acc += width;
            kept.push_str(grapheme);
        }
        if !kept.is_empty() {
            out.push(Span::styled(kept, span.style));
        }
    }
    out.push(Span::styled(ellipsis, tail_style));
    out
}

/// Keep the end of a value within a display width, marking the dropped head
/// with an ellipsis. A target path is identified by its tail, while the head
/// only repeats a directory prefix its sibling rows share, so a row without
/// the room for both keeps the part that tells it apart. A value that already
/// fits is returned unchanged.
pub(crate) fn elide_start(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(s) <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "\u{2026}".to_string();
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for grapheme in s.graphemes(true).rev() {
        let width = UnicodeWidthStr::width(grapheme);
        if used + width > max_width - 1 {
            break;
        }
        used += width;
        kept.push(grapheme);
    }
    let mut out = String::from("\u{2026}");
    for grapheme in kept.iter().rev() {
        out.push_str(grapheme);
    }
    out
}

/// Columns between tab stops when a tab is expanded for display.
const TAB_STOP: usize = 4;

/// Expand tab characters to the next tab stop measured in display columns, so
/// a tab after a wide glyph advances the same way the terminal cursor does.
/// Newlines reset the column; other control characters pass through.
pub(crate) fn expand_tabs(text: &str) -> String {
    if !text.contains('\t') {
        return text.to_string();
    }
    let mut col = 0;
    expand_tabs_at(text, &mut col)
}

/// Expand tabs in one piece of a longer line whose cursor starts at col, and
/// leave col at the display column after the piece. Pieces without a tab are
/// still measured so the next piece starts from the right column.
pub(crate) fn expand_tabs_at(text: &str, col: &mut usize) -> String {
    let mut out = String::with_capacity(text.len());
    for grapheme in text.graphemes(true) {
        match grapheme {
            "\t" => {
                let stop = (*col / TAB_STOP + 1) * TAB_STOP;
                out.push_str(&" ".repeat(stop - *col));
                *col = stop;
            }
            _ if grapheme.chars().any(|c| c == '\n' || c == '\r') => {
                out.push_str(grapheme);
                *col = 0;
            }
            _ => {
                out.push_str(grapheme);
                *col += UnicodeWidthStr::width(grapheme);
            }
        }
    }
    out
}

/// Expand tabs inside each styled span without losing its style; the tab stop
/// carries across span boundaries because the cursor does not reset there.
fn expand_styled_tabs(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    if !spans.iter().any(|s| s.content.contains('\t')) {
        return spans;
    }
    let mut col = 0;
    spans
        .into_iter()
        .map(|span| {
            let text = expand_tabs_at(span.content.as_ref(), &mut col);
            Span::styled(text, span.style)
        })
        .collect()
}

/// Split a single logical line into display rows each no wider than the avail
/// display columns. Tabs are expanded before measuring. Returns at least one
/// row (the expanded input returned whole when it fits, when avail is 0, or
/// when the input is empty). Trailing whitespace is trimmed per wrapped row
/// so a line does not end in a space that would push the next word to its own
/// row.
pub fn wrap_line(text: &str, avail: usize) -> Vec<String> {
    let expanded = expand_tabs(text);
    let text = expanded.as_str();
    if avail == 0 || text.is_empty() {
        return vec![text.to_string()];
    }
    if UnicodeWidthStr::width(text) <= avail {
        return vec![text.to_string()];
    }
    let mut end = 0usize;
    let cells: Vec<WrapCell> = text
        .graphemes(true)
        .map(|grapheme| {
            end += grapheme.len();
            WrapCell {
                text: grapheme.to_string(),
                style: Style::default(),
                end,
            }
        })
        .collect();
    let rows = wrap_cells(text, cells, avail);
    if rows.is_empty() {
        vec![String::new()]
    } else {
        rows.into_iter()
            .map(|row| row.into_iter().map(|cell| cell.text).collect())
            .collect()
    }
}

/// Width-wrap a plain-text block the way a single Ink Text node wraps a user
/// prompt: prefix_first (the angle-bracket lead) is prepended to the first
/// row only; wrapped continuation rows hang at the prefix width so they align
/// with the text after the lead instead of jumping to column 0. Splitting on
/// newlines first preserves explicit line breaks, then each logical line wraps
/// to the pane width minus the prefix.
///
/// The cap argument enables a head+tail display cap: text past the threshold
/// is shown as its first and newest stretches with a marker naming the lines
/// released between them, so a huge paste does not make the renderer iterate
/// the full text each frame; the model still receives the full text, only the
/// display is capped. Returns at least one row.
pub fn wrap_plain_block(
    text: &str,
    prefix_first: &str,
    width: u16,
    cap: Option<usize>,
) -> Vec<String> {
    let display: Cow<str> = match cap {
        Some(max) if text.chars().count() > max => {
            let chars: Vec<char> = text.chars().collect();
            let head: String = chars[..DISPLAY_HEAD_CHARS].iter().collect();
            let tail_start = chars.len() - DISPLAY_TAIL_CHARS;
            let tail: String = chars[tail_start..].iter().collect();
            let hidden = chars[DISPLAY_HEAD_CHARS..tail_start]
                .iter()
                .filter(|c| **c == '\n')
                .count();
            format!("{head}\n… +{hidden} lines …\n{tail}").into()
        }
        _ => text.into(),
    };
    let prefix_w = UnicodeWidthStr::width(prefix_first);
    let indent = " ".repeat(prefix_w);
    let avail = (width as usize).saturating_sub(prefix_w).max(1);
    let mut out: Vec<String> = Vec::new();
    let mut first_row = true;
    for logical in display.split('\n') {
        for wrapped in wrap_line(logical, avail) {
            if first_row {
                out.push(format!("{prefix_first}{wrapped}"));
                first_row = false;
            } else {
                out.push(format!("{indent}{wrapped}"));
            }
        }
    }
    if out.is_empty() {
        out.push(prefix_first.to_string());
    }
    out
}

/// Width-wrap a plain-text block with a per-row prefix (the thought-expand
/// rows: every logical line indented by prefix, wrapped to the pane width
/// minus the prefix width so it cannot overflow the pane). No char cap —
/// reasoning is bounded by the model. Returns at least one row.
pub fn wrap_indented_block(text: &str, prefix: &str, width: u16) -> Vec<String> {
    let avail = (width as usize).saturating_sub(UnicodeWidthStr::width(prefix));
    let mut out: Vec<String> = Vec::new();
    for logical in text.split('\n') {
        for wrapped in wrap_line(logical, avail) {
            out.push(format!("{prefix}{wrapped}"));
        }
    }
    if out.is_empty() {
        out.push(prefix.to_string());
    }
    out
}

/// Soft-wrap a STYLED line (a ratatui Line of Spans) to the available width,
/// preserving each span's style across the wrapped rows. Used by the agent
/// markdown renderer (which emits Line<Vec<Span>>), so long agent lines wrap
/// the same way plain diff/stdout lines do — one wrap helper, three content
/// kinds. The wrap is word-boundary greedy (a space token at the wrap point
/// is dropped); a single non-space token wider than the column is
/// hard-broken on grapheme boundaries. Tabs are expanded first; avail == 0
/// returns the expanded line whole.
pub fn wrap_styled_line(mut line: Line<'static>, avail: usize) -> Vec<Line<'static>> {
    line.spans = expand_styled_tabs(line.spans);
    if avail == 0 {
        return vec![line];
    }
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    if UnicodeWidthStr::width(text.as_str()) <= avail {
        return vec![line];
    }
    let mut end = 0usize;
    let mut cells = Vec::new();
    for span in &line.spans {
        for grapheme in span.content.graphemes(true) {
            end += grapheme.len();
            cells.push(WrapCell {
                text: grapheme.to_string(),
                style: span.style,
                end,
            });
        }
    }
    let rows = wrap_cells(&text, cells, avail);
    if rows.is_empty() {
        vec![Line::default()]
    } else {
        rows.into_iter().map(rebuild_spans).collect()
    }
}

/// Split a line into the prefix that occupies the first width display
/// columns and the spans after it. A prefix can be a glyph plus a
/// non-breaking space, so it is measured in columns rather than characters.
fn split_display_prefix(
    line: Line<'static>,
    width: usize,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let mut prefix: Vec<Span<'static>> = Vec::new();
    let mut body: Vec<Span<'static>> = Vec::new();
    let mut consumed = 0usize;
    let mut in_prefix = true;
    for span in line.spans {
        if !in_prefix {
            body.push(span);
            continue;
        }
        let text = span.content.into_owned();
        let mut kept = String::new();
        let mut rest = String::new();
        let mut split_at = text.len();
        let mut straddled = false;
        for (offset, grapheme) in text.grapheme_indices(true) {
            let w = UnicodeWidthStr::width(grapheme);
            if consumed + w > width {
                // This grapheme crosses the boundary, so it belongs to the
                // body: the prefix never grows past the width it stands for.
                split_at = offset;
                straddled = true;
                break;
            }
            consumed += w;
            kept.push_str(grapheme);
            split_at = offset + grapheme.len();
        }
        if !straddled && consumed < width {
            // The span ended before the prefix did: keep it whole and keep
            // consuming the next span.
            prefix.push(Span::styled(text, span.style));
            continue;
        }
        in_prefix = false;
        prefix.push(Span::styled(kept, span.style));
        rest.push_str(&text[split_at..]);
        if !rest.is_empty() {
            body.push(Span::styled(rest, span.style));
        }
    }
    (prefix, body)
}

/// Wrap a line that already carries an indent of a known display width.
///
/// The first row keeps that prefix; continuation rows repeat it as spaces.
/// Both are wrapped against the same remaining budget, so the first row and
/// its continuations end at the same column. Wrapping the full width and
/// re-adding the indent afterwards makes every continuation wider than the
/// row above it by the indent, which is the clipping this exists to prevent.
pub fn wrap_hanging(mut line: Line<'static>, indent_w: usize, avail: usize) -> Vec<Line<'static>> {
    line.spans = expand_styled_tabs(line.spans);
    if avail == 0 {
        return vec![line];
    }
    if indent_w >= avail {
        // The pane is narrower than the indent: there is no column left to
        // wrap into, so the row goes out whole and the terminal clips it.
        return vec![line];
    }
    let (prefix, body) = split_display_prefix(line, indent_w);
    let budget = avail - indent_w;
    wrap_styled_line(Line::from(body), budget)
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut spans: Vec<Span<'static>> = if i == 0 {
                prefix.clone()
            } else {
                vec![Span::raw(" ".repeat(indent_w))]
            };
            spans.extend(row.spans);
            Line::from(spans)
        })
        .collect()
}

#[derive(Clone)]
struct WrapCell {
    text: String,
    style: Style,
    end: usize,
}

fn wrap_cells(text: &str, cells: Vec<WrapCell>, avail: usize) -> Vec<Vec<WrapCell>> {
    let breaks: HashSet<usize> = unicode_linebreak::linebreaks(text)
        .map(|(offset, _)| offset)
        .collect();
    let mut rows = Vec::new();
    let mut start = 0usize;
    let mut first = true;
    while start < cells.len() {
        if !first {
            while start < cells.len() && cells[start].text == " " {
                start += 1;
            }
        }
        if start == cells.len() {
            break;
        }
        let mut width = 0usize;
        let mut cursor = start;
        let mut last_break = None;
        while cursor < cells.len() {
            let cell = &cells[cursor];
            let cell_width = UnicodeWidthStr::width(cell.text.as_str());
            let space = cell.text == " ";
            if width + cell_width > avail && width > 0 && !space {
                break;
            }
            width += cell_width;
            cursor += 1;
            if breaks.contains(&cell.end) {
                last_break = Some(cursor);
            }
        }
        let end = if cursor == cells.len() {
            cursor
        } else {
            last_break
                .filter(|end| *end > start)
                .unwrap_or(cursor.max(start + 1))
        };
        let row = trim_cells(cells[start..end].to_vec());
        if !row.is_empty() {
            rows.push(row);
        }
        start = end;
        first = false;
    }
    rows
}

fn trim_cells(mut row: Vec<WrapCell>) -> Vec<WrapCell> {
    while row.last().is_some_and(|cell| cell.text == " ") {
        row.pop();
    }
    row
}

fn rebuild_spans(row: Vec<WrapCell>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut acc = String::new();
    let mut acc_style: Option<Style> = None;
    for cell in row {
        if acc_style != Some(cell.style) {
            if !acc.is_empty() {
                spans.push(Span::styled(take(&mut acc), acc_style.unwrap_or_default()));
            }
            acc_style = Some(cell.style);
        }
        acc.push_str(&cell.text);
    }
    if !acc.is_empty() {
        spans.push(Span::styled(acc, acc_style.unwrap_or_default()));
    }
    Line::from(spans)
}

/// The largest scroll offset a wrapped body needs to bring its last row
/// into a viewport of height rows: the wrapped row count minus the viewport,
/// or zero when the body fits. Shared by the detail views so the offset a
/// key press clamps against matches the rows the renderer produced.
pub(crate) fn max_scroll_offset(body: &[Line<'static>], width: u16, height: u16) -> u16 {
    let rendered_rows: usize = body
        .iter()
        .cloned()
        .map(|line| wrap_styled_line(line, width as usize).len())
        .sum();
    u16::try_from(rendered_rows.saturating_sub(height as usize)).unwrap_or(u16::MAX)
}

/// Pad a string to a display width so the columns after it line up across
/// rows. Counts columns rather than characters, so a wide glyph cannot shift
/// the columns that follow it. A string already at the width is returned
/// unchanged.
pub(crate) fn pad_width(text: &str, width: usize) -> String {
    let used = UnicodeWidthStr::width(text);
    if used >= width {
        return text.to_string();
    }
    let mut out = text.to_string();
    out.push_str(&" ".repeat(width - used));
    out
}

/// The first row a cursor-driven list body shows so the selected row stays on
/// screen. The window follows the selection down once it passes the last
/// visible row, and the tail of the list is what a selection near the end
/// shows. Zero when the list fits, so a short list renders from its first row.
///
/// The caller passes the row the cursor stands on among the rendered rows, not
/// its index among the selectable items: a section heading occupies a row of
/// its own, so the two numbers part company wherever headings sit.
pub(crate) fn cursor_window_offset(selected: usize, rows: usize, height: u16) -> u16 {
    let height = height as usize;
    if height == 0 || rows <= height {
        return 0;
    }
    let offset = selected.saturating_sub(height - 1).min(rows - height);
    u16::try_from(offset).unwrap_or(u16::MAX)
}

/// Collapse internal newlines and whitespace runs into single spaces so a
/// single-paragraph notice never draws blank-separated indented blocks, while
/// joining adjacent wide CJK characters without inserting ASCII spaces.
pub(crate) fn collapse_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_wide = false;
    for word in raw.split_whitespace() {
        let first_wide = word
            .chars()
            .next()
            .and_then(UnicodeWidthChar::width)
            .is_some_and(|w| w == 2);
        if !out.is_empty() && (!prev_wide || !first_wide) {
            out.push(' ');
        }
        out.push_str(word);
        prev_wide = word
            .chars()
            .last()
            .and_then(UnicodeWidthChar::width)
            .is_some_and(|w| w == 2);
    }
    out
}

#[cfg(test)]
mod tests;
