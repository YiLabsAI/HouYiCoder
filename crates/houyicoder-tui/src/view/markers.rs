//! Styling and row-planning for the transcript's glyph-led tool call rows,
//! result bodies, and unified diff blocks. styled_row colors a call or
//! continuation row by outcome; result_body_rows lays out a multi-line result
//! body with a gutter, continuation indent, and collapse + Ctrl+O expand. For an Edit/MultiEdit
//! result body the renderer parses the unified diff into structured sections
//! (consuming the @@ header as metadata, never rendering it) and lays out a
//! line-numbered green/red gutter with a dim "..." between sections — a
//! structured-diff section + numbered-line + interspersed-gap shape.
//! Both result helpers are pure (no App, no Frame) so the layout is unit-
//! testable in isolation.

use crate::records::ToolOutcome;
use crate::selection::{TAG_DIFF_ADD, TAG_DIFF_CTX, TAG_DIFF_DEL, TAG_DIFF_SECTION, TAG_PLAIN};
use crate::transcript::markdown::{highlighter_for_path, syn_to_ratatui, syntax_set};
use crate::view::word_diff::WordDiffPart;
use crate::view::{ERROR_RED, SUCCESS_GREEN};
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use unicode_width::UnicodeWidthStr;

mod diff_plan;
use crate::selection::diff_gutter_skip;
use crate::view::line_wrap::wrap_line;
use diff_plan::{DiffKind, PlanKind, PlanRow, plan_diff_body};
use std::mem::take;

/// One planned display row: the selection tag, the row text (gutter + content
/// for stable width + copy), the per-row outcome (Some on the summary, and on
/// error or hook-blocked continuations), the result call_id (for Ctrl+O), and
/// the word-level diff parts (Some on a paired remove+add below threshold).
pub(crate) type PlannedRow = (
    u8,
    String,
    Option<ToolOutcome>,
    Option<String>,
    Option<Vec<WordDiffPart>>,
);

/// Always collapse a normal tool result body to the head (COLLAPSE_SHOW lines)
/// plus a Ctrl+O hint — caps at 3 wrapped lines so regular output never buries
/// the conversation. Error and hook-blocked diagnostics keep a taller head
/// (ERROR_COLLAPSE_SHOW lines) so multi-rule gate violations and their rewrite
/// guidance remain readable without manual expansion.
pub(crate) const COLLAPSE_SHOW: usize = 3;
pub(crate) const ERROR_COLLAPSE_SHOW: usize = 10;

/// Visible wrapped-row budget before a tool result body collapses.
pub(crate) fn collapse_limit(outcome: Option<ToolOutcome>) -> usize {
    match outcome {
        Some(ToolOutcome::Error | ToolOutcome::Blocked) => ERROR_COLLAPSE_SHOW,
        _ => COLLAPSE_SHOW,
    }
}

/// Pre-truncate a body's logical lines to a byte budget (a maxChars pre-cut
/// of COLLAPSE_SHOW * wrap_width * 4). Stops at the last line that fits within
/// the budget; if even the first line exceeds it, takes a char-prefix so the
/// summary still shows something. Returns the kept lines + whether any lines
/// were dropped (the caller estimates the remaining count from the original
/// length, not from the kept prefix). A char-prefix (not a byte slice) keeps
/// the string valid UTF-8.
fn pretruncate_lines(blines: &[&str], max_chars: usize) -> (Vec<String>, bool) {
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut truncated = false;
    for l in blines {
        let need = used + l.len() + 1;
        if need > max_chars {
            truncated = true;
            break;
        }
        used = need;
        out.push(l.to_string());
    }
    if out.is_empty() && !blines.is_empty() {
        // First line alone exceeds the budget — take a char-prefix; the line
        // was truncated (content cut) even though out has one element.
        out.push(blines[0].chars().take(max_chars).collect());
        truncated = true;
    }
    (out, truncated)
}

/// Style a glyph-led row (⏺ call or ⎿ continuation/result) with outcome-based
/// colors: the call glyph ⏺ is colored by the call's resolved outcome (running
/// cyan, success green, user refusal yellow, error or hook block red) + the
/// tool name BOLD; the result gutter ⎿ is dim with the body in the default
/// foreground for success and red for errors and hook blocks, including their
/// indented continuation lines. An Edit diff summary bolds the counts. Other
/// rows return None so the caller falls back to highlighted_line.
pub(crate) fn styled_row(row: &str, outcome: Option<ToolOutcome>) -> Option<Line<'static>> {
    let cyan = Style::new().fg(Color::Cyan);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let dim = Style::new().fg(Color::DarkGray);
    let green = Style::new().fg(SUCCESS_GREEN);
    let red = Style::new().fg(ERROR_RED);
    let glyph_style = match outcome {
        Some(ToolOutcome::Success) => green,
        Some(ToolOutcome::Error | ToolOutcome::Blocked) => red,
        // A user refusal is a choice the operator can revisit, so it reads as
        // a warning rather than as a failure or policy violation.
        Some(ToolOutcome::Refused) => Style::new().fg(Color::Yellow),
        Some(ToolOutcome::NotRun) => dim,
        Some(ToolOutcome::Running) | None => cyan,
    };
    let set = detect_glyph_set();
    let tool_prefix = format!("{} ", set.tool_marker());
    if let Some(rest) = row.strip_prefix(tool_prefix.as_str()) {
        // "call Name(args...)" — bold the tool name, glyph by outcome, args
        // plain. The glyph comes from the same set that generated the row.
        let (name, args) = match rest.find('(') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let mut spans: Vec<Span<'static>> = vec![
            Span::styled(set.tool_marker(), glyph_style),
            Span::raw(" "),
            Span::styled(name.to_string(), bold),
        ];
        if !args.is_empty() {
            spans.push(Span::raw(args.to_string()));
        }
        return Some(Line::from(spans));
    }
    let gutter_prefix = format!("  {}  ", set.result_gutter());
    if let Some(rest) = row.strip_prefix(gutter_prefix.as_str()) {
        // Result row: the ⎿ gutter is dim. The body uses the default
        // foreground for success/running/none (stdout is plain text, not a
        // semantic signal — green-washing it drowns the color channel
        // reserved for errors), and red only for Error. An Edit diff
        // summary ("Added N lines, removed M lines") bolds the counts.
        let body_style = match outcome {
            Some(ToolOutcome::Error | ToolOutcome::Blocked) => red,
            _ if rest == "(no output)" => dim,
            _ => Style::new().fg(Color::Reset),
        };
        let body_spans = if rest.starts_with("Added ") || rest.starts_with("Removed ") {
            bold_digit_spans(rest, body_style)
        } else {
            vec![Span::styled(rest.to_string(), body_style)]
        };
        let mut spans = vec![Span::styled(gutter_prefix.clone(), dim)];
        spans.extend(body_spans);
        return Some(Line::from(spans));
    }
    let hidden = format!("     {} +", set.ellipsis());
    if row.starts_with(hidden.as_str()) && row.ends_with(" lines") {
        return Some(Line::from(Span::styled(row.to_string(), dim)));
    }
    if matches!(outcome, Some(ToolOutcome::Error | ToolOutcome::Blocked))
        && let Some(rest) = row.strip_prefix("     ")
    {
        return Some(Line::from(vec![
            Span::raw("     "),
            Span::styled(rest.to_string(), red),
        ]));
    }
    None
}

/// Split a summary string into spans where digit runs are BOLD (the count
/// numbers in "Added N lines, removed M lines") and the surrounding text
/// carries the base style. Bolds the counts in the Edit summary head;
/// other result summaries pass through as a single span.
fn bold_digit_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let bold = base.add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut acc = String::new();
    let mut in_digits = false;
    for (ch, is_digit) in text.chars().map(|c| (c, c.is_ascii_digit())) {
        if is_digit != in_digits {
            if !acc.is_empty() {
                let style = if in_digits { bold } else { base };
                spans.push(Span::styled(take(&mut acc), style));
            }
            in_digits = is_digit;
        }
        acc.push(ch);
    }
    if !acc.is_empty() {
        let style = if in_digits { bold } else { base };
        spans.push(Span::styled(acc, style));
    }
    spans
}

/// Strip blank lines from both edges of a result body without allocating.
/// A line counts as blank when it holds only whitespace, so indentation
/// inside the first content line survives untouched: trimming the whole
/// string would eat the leading spaces of the first line and break pasted
/// code or a table's layout.
pub(crate) fn trim_blank_edge_lines(body: &str) -> &str {
    let mut start = 0;
    let mut end = 0;
    let mut found = false;
    let mut offset = 0;
    for part in body.split_inclusive('\n') {
        let line = part.strip_suffix('\n').unwrap_or(part);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if !line.trim().is_empty() {
            if !found {
                start = offset;
                found = true;
            }
            end = offset + line.len();
        }
        offset += part.len();
    }
    if found { &body[start..end] } else { "" }
}

/// Move trailing blank rows at a fold boundary from the visible side to the
/// hidden count. The preview must stay a strict prefix of the expanded body,
/// so rather than skipping a blank row to reach later content, the boundary
/// pulls back one row at a time and the hint grows to match.
fn trim_collapsed_tail_blanks(wrows: &[String], shown: usize, hidden: usize) -> (usize, usize) {
    let mut shown = shown.min(wrows.len());
    let mut hidden = hidden;
    while shown > 1 && wrows[shown - 1].trim().is_empty() {
        shown -= 1;
        hidden += 1;
    }
    (shown, hidden)
}

/// Build the display rows for a tool result body (Ctrl+O collapse + gutter +
/// continuation indent). Pure (no App borrow) so the layout is unit-testable.
/// Returns one row per visible line as (tag, text, outcome, callid): the
/// summary row carries the ⎿ gutter + the result's outcome + the call_id (so
/// Ctrl+O can target it); continuation rows are 5-space indented and carry the
/// outcome only for error or hook-blocked bodies; a collapsed body ends in a
/// dim +N lines hint row. For an Edit diff body the continuation rows carry a
/// line-number + sigil gutter and a dim "..." separates sections; expanded bodies
/// show every row; bodies at or under collapse_limit(outcome) never collapse.
pub(crate) fn result_body_rows(
    body: &str,
    call_id: &str,
    outcome: Option<ToolOutcome>,
    expanded: bool,
    is_diff: bool,
    width: u16,
) -> Vec<PlannedRow> {
    if is_diff && let Some(plan) = plan_diff_body(body, width) {
        return render_diff_plan(&plan, call_id, outcome, expanded);
    }
    let plain = TAG_PLAIN;
    // Blank lines at either edge are layout noise, not content: a fetched
    // page or a command that ends in a newline would otherwise render an
    // empty summary row, inflate the line count past the collapse threshold,
    // and spend the collapsed byte budget on blank rows.
    let trimmed = trim_blank_edge_lines(body);
    if trimmed.is_empty() {
        return vec![(
            plain,
            format!("  {}  (no output)", detect_glyph_set().result_gutter()),
            outcome,
            Some(call_id.to_string()),
            None,
        )];
    }
    let blines: Vec<&str> = trimmed.lines().collect();
    // Reserve 10 columns as a safety margin against overflow — a wide CJK
    // char or an unexpected control sequence at the pane edge can push the
    // cursor past the last column and wrap or scroll. 10 is the proven safe
    // margin (5 was too tight: a single width-2 char at the boundary still
    // The result gutter is 5 columns: the prefix " ⎿ " and the continuation
    // indent "    ". Floor at 1 so a very narrow pane still wraps.
    const RESULT_GUTTER_WIDTH: usize = 5;
    let avail = usize::from(width)
        .saturating_sub(RESULT_GUTTER_WIDTH)
        .max(1);
    // Soft-wrap each logical line so a long stdout / read-content line shows
    // its full content across rows (an old renderer truncated
    // stdout to the pane edge — a limitation that lost the line tail; wrapping
    // preserves it). The COLLAPSED path pre-truncates the INPUT before wrap
    // (a maxChars = SHOW * width * 4 pre-cut) so a
    // pathological body (cat of a minified file, a 64MB binary dump) does not
    // make the count path wrap the whole thing; the remaining count is
    // estimated from the original length. The EXPANDED path wraps the full
    // body; the 4000-row viewable cap bounds the transcript as a whole.
    let limit = collapse_limit(outcome);
    let total_chars = trimmed.chars().count();
    let (wrows, hidden) = if expanded {
        let mut w = Vec::new();
        for l in &blines {
            if avail == 0 {
                w.push((*l).to_string());
            } else {
                w.extend(wrap_line(l, avail));
            }
        }
        (w, 0)
    } else {
        let max_chars = limit.saturating_mul(avail).saturating_mul(4);
        let (pre, was_truncated) = pretruncate_lines(&blines, max_chars);
        let mut w = Vec::new();
        for l in &pre {
            if avail == 0 {
                w.push(l.clone());
            } else {
                w.extend(wrap_line(l, avail));
            }
        }
        let remaining_after_wrap = w.len().saturating_sub(limit);
        let estimated = if was_truncated {
            let est_total_rows = total_chars.max(1).div_ceil(avail.max(1));
            remaining_after_wrap.max(est_total_rows.saturating_sub(limit))
        } else {
            remaining_after_wrap
        };
        (w, estimated)
    };
    // When exactly 1 row is hidden, show it instead of writing a
    // "… +1 lines" hint — a single hidden row is worth a row, not a
    // placeholder. The user came to read the content; one more row is
    // cheaper than a hint they have to act on.
    let show_extra = !expanded && hidden == 1;
    let shown = if expanded {
        wrows.len()
    } else if show_extra {
        (limit + 1).min(wrows.len())
    } else {
        limit.min(wrows.len())
    };
    let suppress_hint = show_extra;
    let show_hint = hidden > 0 && !suppress_hint;
    let (shown, hidden) = if show_hint {
        trim_collapsed_tail_blanks(&wrows, shown, hidden)
    } else {
        (shown, hidden)
    };
    let mut out = Vec::with_capacity(shown + usize::from(show_hint));
    // Every row of a foldable result carries the call id, so a click on the
    // fold hint or any body row toggles. A short result keeps None on its
    // continuation rows, since there is nothing to expand.
    let foldable = show_hint || expanded;
    // The edge trim above guarantees a non-empty first row, so the summary
    // never shows a bare gutter.
    let first = wrows.first().map(String::as_str).unwrap_or("");
    out.push((
        plain,
        format!("  {}  {first}", detect_glyph_set().result_gutter()),
        outcome,
        Some(call_id.to_string()),
        None,
    ));
    let cont_outcome = outcome.filter(|o| matches!(o, ToolOutcome::Error | ToolOutcome::Blocked));
    for l in wrows.iter().skip(1).take(shown.saturating_sub(1)) {
        // Continuation rows align to the result-text column (a 5-space indent
        // matching the 2-space ⎿ gutter + the ⎿ glyph + two spaces) with no
        // repeat ⎿ — continuations are indented rather than
        // re-glyphed every line, so the eye reads the body as one block.
        out.push((
            plain,
            format!("     {l}"),
            cont_outcome,
            foldable.then(|| call_id.to_string()),
            None,
        ));
    }
    if show_hint {
        // In-app collapse form: the expand-hint
        // suffix is suppressed inside the virtual list (no terminal scrollback
        // to expand into) and leaves a clean "+N lines" tail aligned to the
        // body. Ctrl+O still expands (toggle_focused_result_expand),
        // the verbose inline hint text is dropped so a long transcript is not
        // littered with "Ctrl+O to expand" on every collapsed result.
        out.push((
            plain,
            format!("     {} +{hidden} lines", detect_glyph_set().ellipsis()),
            None,
            Some(call_id.to_string()),
            None,
        ));
    }
    out
}

/// Render a parsed diff plan to display rows: the summary row (⎿ gutter +
/// outcome + call_id) followed by the line-numbered diff rows with a dim
/// "..." gap between sections, under the same COLLAPSE_SHOW + Ctrl+O expand
/// regime as a plain body. The gutter is right-aligned to the plan's max
/// line-number width; each diff row is <indent><num> <sigil> <text>.
fn render_diff_plan(
    plan: &[PlanRow],
    call_id: &str,
    outcome: Option<ToolOutcome>,
    _expanded: bool,
) -> Vec<PlannedRow> {
    // Diffs render in full (no line cap — a structured-diff list
    // has none, unlike stdout's truncated-content cap). Right-align every
    // line number to the widest one so the gutter column does not raggedly
    // shift as numbers grow. Min 1 so a single-digit diff still has a column.
    let max_w = plan
        .iter()
        .filter_map(|r| r.num)
        .map(|n| n.to_string().len())
        .max()
        .unwrap_or(1)
        .max(1);
    let mut out = Vec::with_capacity(plan.len());
    for row in plan.iter() {
        match row.kind {
            PlanKind::Summary => {
                let first = if row.text.trim().is_empty() {
                    "(no output)".to_string()
                } else {
                    row.text.clone()
                };
                out.push((
                    TAG_PLAIN,
                    format!("  {}  {first}", detect_glyph_set().result_gutter()),
                    outcome,
                    Some(call_id.to_string()),
                    None,
                ));
            }
            PlanKind::Gap => {
                // Dim "..." between sections — the intersperse
                // separator for the omitted unchanged context.
                out.push((TAG_DIFF_SECTION, "...".to_string(), None, None, None));
            }
            PlanKind::Diff(kind) => {
                let sigil = match kind {
                    DiffKind::Add => '+',
                    DiffKind::Remove => '-',
                    DiffKind::Context => ' ',
                };
                let tag = match kind {
                    DiffKind::Add => TAG_DIFF_ADD,
                    DiffKind::Remove => TAG_DIFF_DEL,
                    DiffKind::Context => TAG_DIFF_CTX,
                };
                // num=None marks a soft-wrapped continuation row: a blank
                // gutter (spaces, number suppressed) so the wrap reads as one
                // block; the sigil is preserved across the continuation.
                // Layout: sigil + space + right-aligned number + space +
                // content — marker at col 0, no indent lead.
                let num_str = match row.num {
                    Some(n) => format!("{:>w$}", n, w = max_w),
                    None => " ".repeat(max_w),
                };
                out.push((
                    tag,
                    format!("{} {} {}", sigil, num_str, row.text),
                    None,
                    None,
                    row.word.clone(),
                ));
            }
        }
    }
    out
}

/// The display-row count a tool result body renders to. Delegates directly
/// to result_body_rows(...).len() so the count path and the render path share
/// ONE source of truth — the is_diff gate, the @@ header consumption, the
/// inter-diff section "..." gap insertion, and the COLLAPSE_SHOW + Ctrl+O math all
/// live in result_body_rows + plan_diff_body, never duplicated. A separate
/// A separately-maintained count copy was a drift class (an is_diff=false body
/// that happened to contain @@ made count consume the @@ as a diff while render
/// treated it as plain stdout → scroll/search-jump off by the gap count);
/// delegating closes it structurally, not by vigilance.
#[cfg(test)]
pub(crate) fn result_row_count(body: &str, expanded: bool, is_diff: bool, width: u16) -> usize {
    result_body_rows(body, "", None, expanded, is_diff, width).len()
}

/// Render a diff row where the marker and line-number gutter are colored by
/// tag with additions green, removals red, and the inter-diff section gap dim. The
/// gutter is found via diff_gutter_skip with sigil at col 0. Additions and
/// removals also carry a tinted background across the WHOLE pane width
/// (a trailing run of bg-styled spaces pads the row so a changed line
/// reads as a solid green/red bar — the space-repeat fill).
/// When word-parts are present (an adjacent remove+add pair below the
/// change threshold), the content splits into word-spans so just the
/// changed words get a darker, more-saturated background. The width is
/// the pane inner width so the padding reaches the right edge. State does not
/// carry to the next row, so a caller rendering a whole block uses diff_rows.
pub(crate) fn diff_row(
    row: &str,
    tag: u8,
    width: u16,
    word: Option<&[WordDiffPart]>,
    lang: Option<&str>,
) -> Line<'static> {
    let mut highlighter = lang.and_then(highlighter_for_path);
    diff_row_with(row, tag, width, word, highlighter.as_mut())
}

/// Colour a whole diff block, keeping the grammar's state across its rows. A
/// block comment or a multi-line string opened on one row decides how the rows
/// after it read, so one highlighter per block is what keeps the colours and
/// the text agreeing.
pub(crate) fn diff_rows(
    rows: &[(u8, String, Option<Vec<WordDiffPart>>)],
    width: u16,
    lang: Option<&str>,
) -> Vec<Line<'static>> {
    let mut highlighter = lang.and_then(highlighter_for_path);
    rows.iter()
        .map(|(tag, text, word)| {
            diff_row_with(text, *tag, width, word.as_deref(), highlighter.as_mut())
        })
        .collect()
}

fn diff_row_with(
    row: &str,
    tag: u8,
    width: u16,
    word: Option<&[WordDiffPart]>,
    highlighter: Option<&mut HighlightLines<'static>>,
) -> Line<'static> {
    let dim = Style::new().fg(Color::DarkGray);
    let green = Style::new().fg(SUCCESS_GREEN).bg(Color::Rgb(28, 38, 32));
    let red = Style::new().fg(ERROR_RED).bg(Color::Rgb(42, 28, 32));
    // Darker, more-saturated word backgrounds so a changed word stands out
    // against the dim line bar (darker per-word backgrounds for added/removed
    // words).
    let word_green = Style::new()
        .fg(Color::Rgb(180, 240, 200))
        .bg(Color::Rgb(46, 120, 70));
    let word_red = Style::new()
        .fg(Color::Rgb(255, 180, 190))
        .bg(Color::Rgb(120, 50, 56));
    // TAG_DIFF_SECTION marks the inter-diff section "..." gap (the @@ header is consumed
    // as metadata by plan_diff_body, never emitted as a row), so it renders
    // dim rather than the old cyan @@ rendering.
    let style = match tag {
        TAG_DIFF_ADD => green,
        TAG_DIFF_DEL => red,
        TAG_DIFF_SECTION => dim,
        _ => dim,
    };
    let content_start = diff_gutter_skip(row).min(row.len());
    let mut spans: Vec<Span<'static>> = Vec::new();
    // The marker + line-number gutter (before the content) inherits the row
    // background so the tint starts at col 0; its foreground is the row's
    // sigil color (green/red/dim). Marker at col 0, no indent lead.
    if content_start > 0 {
        spans.push(Span::styled(row[..content_start].to_string(), style));
    }
    if let Some(parts) = word
        && matches!(tag, TAG_DIFF_ADD | TAG_DIFF_DEL)
    {
        spans.extend(word_diff_spans(parts, tag, style, word_green, word_red));
    } else {
        spans.extend(content_spans(&row[content_start..], style, highlighter));
    }

    // Pad to the pane width with bg-styled spaces so the bar fills the row
    // (only add/remove carry a background; context + the gap stay bare).
    if let Some(bg) = style.bg {
        let content_w: usize = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum();
        if let Some(pad) = (width as usize).checked_sub(content_w)
            && pad > 0
        {
            spans.push(Span::styled(" ".repeat(pad), Style::new().bg(bg)));
        }
    }
    Line::from(spans)
}

/// Split a diff line's content into syntax-coloured spans.
///
/// The foreground carries what the code is; the background carries what
/// changed. That split is the whole point of a coloured diff: a reader must be
/// able to see a new keyword and a new local variable at once, which a single
/// green line cannot show. The row's own style is the base, so its background
/// survives under every syntax colour and the bar still reads solid.
///
/// A line whose language is unknown, or whose grammar declines it, renders as
/// one plain span: a wrong colour is worse than none, and the row already says
/// add or remove through its bar.
fn content_spans(
    text: &str,
    base: Style,
    highlighter: Option<&mut HighlightLines<'static>>,
) -> Vec<Span<'static>> {
    // The change sigil leads the content and marks what happened to the line,
    // so it keeps the row's own colour. Handing it to the grammar makes an
    // added line's plus sign render as an operator in the text colour, which
    // is the one glyph on the row that must not lose its meaning.
    let (sigil, code) = match text.char_indices().nth(1) {
        Some((_, ' ')) if text.starts_with(['+', '-', ' ']) => text.split_at(1),
        _ => ("", text),
    };
    let mut spans = Vec::new();
    if !sigil.is_empty() {
        spans.push(Span::styled(sigil.to_string(), base));
    }
    let plain = || vec![Span::styled(code.to_string(), base)];
    let Some(ranges) = highlighter.and_then(|h| h.highlight_line(code, syntax_set()).ok()) else {
        spans.extend(plain());
        return spans;
    };
    spans.extend(
        ranges
            .into_iter()
            .filter(|(_, piece)| !piece.is_empty())
            .map(|(syn, piece)| {
                let syntax = syn_to_ratatui(syn);
                // The syntax colour wins on the foreground and the row's
                // style keeps the background, so the change bar is never
                // overwritten by a grammar's idea of a comment's colour.
                Span::styled(piece.to_string(), base.patch(syntax))
            }),
    );
    spans
}

/// The per-word spans for a word-diff content row. On a remove row show the
/// equal and removed parts; on an add row show the equal and added parts
/// (the shouldShow filter — remove shows equal+removed, add shows equal+added).
/// Changed words get the darker word
/// background, equal runs the line-bar background. The style arg is the
/// row's line-bar style (green for add, red for remove); word_green and
/// word_red are the darker per-word styles applied to changed words.
fn word_diff_spans(
    parts: &[WordDiffPart],
    tag: u8,
    style: Style,
    word_green: Style,
    word_red: Style,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for part in parts {
        let show = match tag {
            TAG_DIFF_DEL => !part.added,
            TAG_DIFF_ADD => !part.removed,
            _ => false,
        };
        if !show || part.value.is_empty() {
            continue;
        }
        let changed = (tag == TAG_DIFF_ADD && part.added) || (tag == TAG_DIFF_DEL && part.removed);
        let ws = if changed {
            match tag {
                TAG_DIFF_ADD => word_green,
                TAG_DIFF_DEL => word_red,
                _ => style,
            }
        } else {
            style
        };
        out.push(Span::styled(part.value.clone(), ws));
    }
    out
}

#[cfg(test)]
mod tests;
