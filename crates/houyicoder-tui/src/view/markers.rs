//! Styling and row-planning for the transcript's glyph-led tool call rows,
//! result bodies, and unified diff blocks. styled_row colors a row from its
//! typed role and emphasis level; result_body_rows lays out a multi-line result
//! body with a gutter, continuation indent, and collapse and expand, and a
//! structured diff as numbered green and red lines with a dim gap between
//! sections. Both result helpers are pure (no App, no Frame) so the layout is
//! unit-testable in isolation.

use crate::records::ToolOutcome;
use crate::selection::{Emphasis, RowRole};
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
use crate::view::line_wrap::{expand_tabs, expand_tabs_at, wrap_line};
use diff_plan::{DiffKind, PlanKind, PlanRow, plan_diff_body};
use std::mem::take;

/// One planned display row: the row role, the row text (gutter + content for
/// stable width + copy), the per-row outcome (Some on the summary, and on
/// error or hook-blocked continuations), the result call_id (for Ctrl+O), and
/// the word-level diff parts (Some on a paired remove+add below threshold).
pub(crate) type PlannedRow = (
    RowRole,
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

/// The foreground style one emphasis level draws with. Every row role routes
/// its color through this one mapping, so the same kind of information keeps
/// the same visual weight on every render path.
pub(crate) fn emphasis_style(emphasis: Emphasis) -> Style {
    match emphasis {
        Emphasis::Primary => Style::new().fg(Color::Reset),
        Emphasis::Secondary => Style::new().fg(Color::Gray),
        Emphasis::Tertiary => Style::new().fg(Color::DarkGray),
    }
}

/// Style one row from its role, its text, and its outcome. A tool call header
/// colors its glyph by outcome and bolds the tool name in the role's weight; a
/// result body puts the gutter in the dim weight and colors the body by
/// outcome; an edit summary and a completed background task bold their count
/// numbers; a notice title and a fold summary take the secondary weight;
/// previews, truncation notes, and system text take the tertiary weight.
pub(crate) fn styled_row(role: RowRole, row: &str, outcome: Option<ToolOutcome>) -> Line<'static> {
    match role {
        RowRole::ToolCallHeader | RowRole::CompletedTaskCall => call_header_row(role, row, outcome),
        RowRole::ToolResultBody | RowRole::EditSummary | RowRole::CompletedTaskResult => {
            result_body_row(role, row, outcome)
        }
        RowRole::CollapsedSummary | RowRole::NoticeTitle => {
            let base = emphasis_style(role.emphasis());
            Line::from(bold_digit_spans(row, base))
        }
        RowRole::System | RowRole::CollapsedPreview | RowRole::TruncationNote => Line::from(
            Span::styled(row.to_string(), emphasis_style(role.emphasis())),
        ),
        _ => Line::from(Span::raw(row.to_string())),
    }
}

/// Style a tool call chip: the marker colored by the call's outcome, the tool
/// name bold in the role's weight, and the arguments in that weight.
fn call_header_row(role: RowRole, row: &str, outcome: Option<ToolOutcome>) -> Line<'static> {
    let text_style = emphasis_style(role.emphasis());
    let set = detect_glyph_set();
    let tool_prefix = format!("{} ", set.tool_marker());
    let Some(rest) = row.strip_prefix(tool_prefix.as_str()) else {
        return Line::from(Span::styled(row.to_string(), text_style));
    };
    let glyph_style = match outcome {
        Some(ToolOutcome::Success) => Style::new().fg(SUCCESS_GREEN),
        Some(ToolOutcome::Error | ToolOutcome::Blocked) => Style::new().fg(ERROR_RED),
        // A user refusal is a choice the operator can revisit, so it reads as
        // a warning rather than as a failure or policy violation.
        Some(ToolOutcome::Refused) => Style::new().fg(Color::Yellow),
        Some(ToolOutcome::NotRun) => emphasis_style(Emphasis::Tertiary),
        Some(ToolOutcome::Running) | None => Style::new().fg(Color::Cyan),
    };
    let (name, args) = match rest.find('(') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let mut spans: Vec<Span<'static>> = vec![
        Span::styled(set.tool_marker(), glyph_style),
        Span::raw(" "),
        Span::styled(name.to_string(), text_style.add_modifier(Modifier::BOLD)),
    ];
    if !args.is_empty() {
        spans.push(Span::styled(args.to_string(), text_style));
    }
    Line::from(spans)
}

/// Style a result body row: the gutter or continuation indent stays raw, and
/// the body takes the role's weight, red for errors and hook-blocked output,
/// or the dim weight for the empty-result placeholder. An edit summary and a
/// completed background task bold their count numbers.
fn result_body_row(role: RowRole, row: &str, outcome: Option<ToolOutcome>) -> Line<'static> {
    let set = detect_glyph_set();
    let gutter_prefix = format!("  {}  ", set.result_gutter());
    let base = emphasis_style(role.emphasis());
    let dim = emphasis_style(Emphasis::Tertiary);
    let error = Style::new().fg(ERROR_RED);
    if let Some(rest) = row.strip_prefix(gutter_prefix.as_str()) {
        let style = match outcome {
            Some(ToolOutcome::Error | ToolOutcome::Blocked) => error,
            _ if rest == "(no output)" => dim,
            _ => base,
        };
        let mut spans = vec![Span::styled(gutter_prefix.clone(), dim)];
        spans.extend(body_spans(role, rest, style));
        return Line::from(spans);
    }
    let body_style = match outcome {
        Some(ToolOutcome::Error | ToolOutcome::Blocked) => error,
        _ => base,
    };
    if let Some(rest) = row.strip_prefix("     ") {
        let mut spans = vec![Span::raw("     ")];
        spans.extend(body_spans(role, rest, body_style));
        return Line::from(spans);
    }
    Line::from(body_spans(role, row, body_style))
}

/// The body spans one result row: digit runs bold when the role emphasizes
/// counts, otherwise one span in the given style.
fn body_spans(role: RowRole, text: &str, style: Style) -> Vec<Span<'static>> {
    match role {
        RowRole::EditSummary | RowRole::CompletedTaskResult => bold_digit_spans(text, style),
        _ => vec![Span::styled(text.to_string(), style)],
    }
}

/// Split a summary string into spans where digit runs are BOLD (the count
/// numbers in "Added N lines, removed M lines") and the surrounding text
/// carries the base style. Bolds the counts in emphasized summaries; other
/// bodies pass through as a single span.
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
/// Returns one row per visible line as (role, text, outcome, callid): the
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
    let plain = RowRole::ToolResultBody;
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
        // In-app collapse form: the hint suffix is suppressed inside the
        // virtual list (no terminal scrollback to expand into) and leaves a
        // clean "+N lines" tail aligned to the body. The expand chord still
        // opens the focused result, and the verbose inline hint is dropped so
        // a long transcript is not littered with expand prompts on every row.
        out.push((
            RowRole::TruncationNote,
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
/// "..." gap between sections, under the same COLLAPSE_SHOW and expand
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
                    RowRole::EditSummary,
                    format!("  {}  {first}", detect_glyph_set().result_gutter()),
                    outcome,
                    Some(call_id.to_string()),
                    None,
                ));
            }
            PlanKind::Gap => {
                // Dim "..." between sections — the intersperse
                // separator for the omitted unchanged context.
                out.push((RowRole::DiffSection, "...".to_string(), None, None, None));
            }
            PlanKind::Diff(kind) => {
                let sigil = match kind {
                    DiffKind::Add => '+',
                    DiffKind::Remove => '-',
                    DiffKind::Context => ' ',
                };
                let role = match kind {
                    DiffKind::Add => RowRole::DiffAdded,
                    DiffKind::Remove => RowRole::DiffRemoved,
                    DiffKind::Context => RowRole::DiffContext,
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
                    role,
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
/// inter-diff section "..." gap insertion, and the COLLAPSE_SHOW and expand math all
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
/// role with additions green, removals red, and the inter-diff section gap dim. The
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
    role: RowRole,
    width: u16,
    word: Option<&[WordDiffPart]>,
    lang: Option<&str>,
) -> Line<'static> {
    let mut highlighter = lang.and_then(highlighter_for_path);
    diff_row_with(row, role, width, word, highlighter.as_mut())
}

/// Colour a whole diff block, keeping the grammar's state across its rows. A
/// block comment or a multi-line string opened on one row decides how the rows
/// after it read, so one highlighter per block is what keeps the colours and
/// the text agreeing.
pub(crate) fn diff_rows(
    rows: &[(RowRole, String, Option<Vec<WordDiffPart>>)],
    width: u16,
    lang: Option<&str>,
) -> Vec<Line<'static>> {
    let mut highlighter = lang.and_then(highlighter_for_path);
    rows.iter()
        .map(|(role, text, word)| {
            diff_row_with(text, *role, width, word.as_deref(), highlighter.as_mut())
        })
        .collect()
}

fn diff_row_with(
    row: &str,
    role: RowRole,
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
    // The DiffSection role marks the inter-diff "..." gap (the @@ header is
    // consumed as metadata by plan_diff_body, never emitted as a row), so it
    // renders dim rather than the old cyan header rendering.
    let style = match role {
        RowRole::DiffAdded => green,
        RowRole::DiffRemoved => red,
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
        && matches!(role, RowRole::DiffAdded | RowRole::DiffRemoved)
    {
        spans.extend(word_diff_spans(parts, role, style, word_green, word_red));
    } else {
        let content = expand_tabs(&row[content_start..]);
        spans.extend(content_spans(&content, style, highlighter));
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
    role: RowRole,
    style: Style,
    word_green: Style,
    word_red: Style,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut col = 0;
    for part in parts {
        let show = match role {
            RowRole::DiffRemoved => !part.added,
            RowRole::DiffAdded => !part.removed,
            _ => false,
        };
        if !show || part.value.is_empty() {
            continue;
        }
        let changed = (role == RowRole::DiffAdded && part.added)
            || (role == RowRole::DiffRemoved && part.removed);
        let ws = if changed {
            match role {
                RowRole::DiffAdded => word_green,
                RowRole::DiffRemoved => word_red,
                _ => style,
            }
        } else {
            style
        };
        out.push(Span::styled(expand_tabs_at(&part.value, &mut col), ws));
    }
    out
}

#[cfg(test)]
mod tests;
