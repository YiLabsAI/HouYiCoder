//! Level 0 of the trajectory pane: the session summary header and the turn
//! list body.
//!
//! The list is the pane's index surface, so it owns the turn title, the
//! column layout, and the boundary separator. The drill-down renderers live in
//! the detail and record_detail modules.

use super::state::{ColumnFloors, SplitFloors};
use super::*;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

use crate::command::render::{count_label, format_tokens};
use crate::view::relative_time::{format_span_ms, session_span_label};

// Rendering

/// Render a boundary separator between turns, when the turn carried one.
/// Only between-turn events reach this path. An in-turn compaction is
/// carried by the turn itself, not as a separator above the next one.
fn boundary_line(boundary: &TurnBoundary, now_secs: u64) -> Line<'static> {
    match boundary {
        TurnBoundary::ContextCleared { at_secs, .. } => line(vec![sp(
            format!(
                "  ── context cleared · {} ──",
                relative_time(now_secs, *at_secs)
            ),
            Color::DarkGray,
        )]),
        TurnBoundary::ModelSwitch(b) => line(vec![sp(
            format!(
                "  ── model {} → {} · {} ──",
                b.from,
                b.to,
                relative_time(now_secs, b.at_secs)
            ),
            Color::DarkGray,
        )]),
        TurnBoundary::Compacted(b) => {
            let bracket = token_bracket(b.pre_tokens, b.post_tokens)
                .map(|bracket| format!(" {bracket}"))
                .unwrap_or_default();
            let count_prefix = if b.count > 1 {
                format!(" {}×", b.count)
            } else {
                String::new()
            };
            let label = if b.idle {
                "idle compacted"
            } else {
                "context compacted"
            };
            line(vec![sp(
                format!(
                    "  ── {label}{count_prefix}{bracket} · {} ──",
                    relative_time(now_secs, b.at_secs)
                ),
                Color::DarkGray,
            )])
        }
    }
}

// Column layout

/// The turn label column's floor, in display columns. Its width follows the
/// widest turn number on screen, so a long session grows the column by the
/// digits it needs instead of shifting every row after it.
const TURN_LABEL_MIN_W: usize = 5;

/// The title column, in display columns. The title is the column that gives
/// way: the two columns either side of it are counted figures a reader needs
/// whole, while a title is already truncated and loses only words.
const TURN_TITLE_W: usize = 28;

/// The model and effort columns, in display columns.
const MODEL_W: usize = MODEL_NAME_W + 2;

/// The gap a column leaves after its content, so two columns never touch.
const COLUMN_GAP_W: usize = 2;

/// The duration column's minimum width, so a turn whose elapsed time crosses
/// a digit boundary (59s to 1m, 999ms to 1.0s) does not shift every column
/// after it for a single frame.
const DURATION_MIN_W: usize = 6;

/// The part of the token cell's width that does not depend on the figures: the
/// two keywords and the spaces that separate them from their numbers.
const TOKENS_FIXED_W: usize = " in ".len() + " out".len();

/// The terminal widths at which the optional columns join. Below them the
/// optional columns are dropped from the least informative end, leaving the
/// turn, its tokens, its duration, and its outcome. Those four fixed columns
/// take about sixty columns between them, so a terminal narrower than that
/// clips the row and no gate here applies.
const CALLS_MIN_WIDTH: usize = 96;
const MODEL_MIN_WIDTH: usize = 124;

/// The share of this turn's input that came from the cache, split into the
/// figure and its unit so the two line up in their own slots. The turn's own
/// derivation decides presence: a count the endpoint never reported, and an
/// account missing one of the two numbers the share is divided from, leave both
/// parts blank rather than reading as a measured miss.
fn cached_parts(t: &TrajectoryTurn) -> (String, String) {
    match t.cache_hit_display_pct() {
        Some(pct) => (format!("{pct:.1}%"), "cached".to_string()),
        None => (String::new(), String::new()),
    }
}

/// The model ids a turn used, fitted to the column budget. One id repeated on
/// every row is noise, so the column is drawn only when the session saw at
/// least two distinct models.
///
/// A turn that switched models names the first id and counts the rest, so the
/// tail of the cell always says the turn used more than one model. A plain
/// truncation of the joined ids would spend the whole budget on the first long
/// id and hide the switch the column exists to report.
fn model_cell(t: &TrajectoryTurn, budget: usize) -> String {
    let Some((first, rest)) = t.models.split_first() else {
        return String::new();
    };
    if rest.is_empty() {
        return truncate_width(&display_model_id(first), budget);
    }
    let suffix = format!(" +{}", rest.len());
    let room = budget.saturating_sub(suffix.chars().count());
    format!(
        "{}{}",
        truncate_width(&display_model_id(first), room),
        suffix
    )
}

/// The turn's tool calls, or that it made none, split into the figure and its
/// unit so the counts line up under each other.
fn calls_parts(t: &TrajectoryTurn) -> (String, String) {
    if t.tool_count > 0 {
        let unit = if t.tool_count == 1 { "call" } else { "calls" };
        (t.tool_count.to_string(), unit.to_string())
    } else {
        (String::new(), "direct".to_string())
    }
}

/// Only a turn that had a failure states one, split into figure and unit; a
/// zero would be noise on every clean row.
fn fails_parts(t: &TrajectoryTurn) -> (String, String) {
    if t.tool_fail > 0 {
        let unit = if t.tool_fail == 1 { "fail" } else { "fails" };
        (t.tool_fail.to_string(), unit.to_string())
    } else {
        (String::new(), String::new())
    }
}

/// The compaction count a turn carried, split into figure and unit. Only a
/// turn that compacted states one. A zero would be noise on every clean row.
fn compacts_parts(t: &TrajectoryTurn) -> (String, String) {
    let n = t.compactions.len();
    if n > 0 {
        let unit = if n == 1 { "compact" } else { "compacts" };
        (n.to_string(), unit.to_string())
    } else {
        (String::new(), String::new())
    }
}

/// The widest cell one column carries across the rows on screen.
fn max_cell_width<F: Fn(&TrajectoryTurn) -> String>(turns: &[&TrajectoryTurn], cell: F) -> usize {
    turns
        .iter()
        .map(|t| UnicodeWidthStr::width(cell(t).as_str()))
        .max()
        .unwrap_or(0)
}

/// A metric column split into a right-aligned figure slot and a left-aligned
/// unit slot, so the unit word starts at one x on every row and the trailing
/// failure marker after the columns lands at one x too.
struct SplitColumn {
    number: usize,
    unit: usize,
    width: usize,
}

/// Measure a split column from the rows on screen. None when no row fills it.
fn split_column<F>(turns: &[&TrajectoryTurn], parts: F) -> Option<SplitColumn>
where
    F: Fn(&TrajectoryTurn) -> (String, String),
{
    let mut number = 0usize;
    let mut unit = 0usize;
    let mut filled = false;
    for t in turns {
        let (n, u) = parts(t);
        if n.is_empty() && u.is_empty() {
            continue;
        }
        filled = true;
        number = number.max(UnicodeWidthStr::width(n.as_str()));
        unit = unit.max(UnicodeWidthStr::width(u.as_str()));
    }
    if !filled {
        return None;
    }
    // A figure slot of at least one column keeps a unit-only cell, such as the
    // no-call row's direct, starting where a counted row's unit starts.
    let number = number.max(1);
    let width = number + 1 + unit + COLUMN_GAP_W;
    Some(SplitColumn {
        number,
        unit,
        width,
    })
}

/// Raise a measured split column to the widths already shown, so a count that
/// loses a digit or a unit that loses a plural does not shift the columns
/// after it.
fn raise_to_floor(mut col: SplitColumn, floor: SplitFloors) -> SplitColumn {
    col.number = col.number.max(floor.number);
    col.unit = col.unit.max(floor.unit);
    col.width = col.number + 1 + col.unit + COLUMN_GAP_W;
    col
}

/// Render one split cell into its column: the figure right-aligned, the unit
/// left-aligned, both padded to the column so the next column never moves.
fn split_cell(number: &str, unit: &str, col: &SplitColumn) -> String {
    let body = format!(
        "{:>number_w$} {:<unit_w$}",
        number,
        unit,
        number_w = col.number,
        unit_w = col.unit,
    );
    pad(&body, col.width)
}

/// Right-align a cell in its column, padding on the left, so the figure's right
/// edge holds the same x on every row.
fn pad_start(text: &str, width: usize) -> String {
    let text = sanitize_display(text);
    let w = UnicodeWidthStr::width(text.as_str());
    if w >= width {
        return text;
    }
    let mut out = " ".repeat(width - w);
    out.push_str(&text);
    out
}

/// The column widths for one render of the turn list.
///
/// A table's columns are one decision for the whole screen rather than a
/// per-row choice: a cell wider than its column pushes every column after it
/// out of line, which reads as two rows that disagree. The columns whose
/// figures grow with the session are therefore sized from the widest cell on
/// screen, and a column no visible row fills is dropped, because a column of
/// blanks costs the row width while saying nothing.
pub(super) struct TurnColumns {
    /// The turn label column, sized to the widest turn number on screen.
    label_width: usize,
    /// The token cell's two subcolumns: one cell on the row, sized as two, so
    /// the figures line up under each other instead of drifting with the width
    /// of the figure beside them.
    in_width: usize,
    out_width: usize,
    /// The whole token cell: both subcolumns plus the keywords between them.
    tokens_width: usize,
    cached: Option<SplitColumn>,
    model: bool,
    calls: Option<SplitColumn>,
    fails: Option<SplitColumn>,
    compacts: Option<SplitColumn>,
    /// The duration column's right-align width, the widest figure on screen.
    duration_width: usize,
}

impl TurnColumns {
    /// The widths for the rows about to be drawn at this terminal width.
    ///
    /// Floors from earlier frames raise a column that the rows in hand would
    /// otherwise shrink: a figure that loses a digit must not move the columns
    /// to its right.
    fn for_rows(
        rows: &[TrajectoryRow],
        width: usize,
        show_per_turn_model: bool,
        floors: ColumnFloors,
    ) -> Self {
        let turns: Vec<&TrajectoryTurn> = rows
            .iter()
            .filter_map(|row| match row {
                TrajectoryRow::Turn(t) => Some(t),
                TrajectoryRow::Bg(_) => None,
            })
            .collect();
        let in_width = max_cell_width(&turns, |t| tokens_or_dash(t.tokens_in)).max(floors.in_width);
        let out_width =
            max_cell_width(&turns, |t| tokens_or_dash(t.tokens_out)).max(floors.out_width);
        let label_width = turns
            .iter()
            .map(|t| UnicodeWidthStr::width(format!("T{}", t.n).as_str()) + COLUMN_GAP_W)
            .max()
            .unwrap_or(0)
            .max(TURN_LABEL_MIN_W)
            .max(floors.label_width);
        TurnColumns {
            label_width,
            in_width,
            out_width,
            tokens_width: in_width + out_width + TOKENS_FIXED_W + COLUMN_GAP_W,
            cached: split_column(&turns, cached_parts).map(|c| raise_to_floor(c, floors.cached)),
            // The model column joins as soon as the row can hold it: a turn
            // that switched models states that fact here, and hiding the column
            // on a common terminal hid the switch itself.
            model: show_per_turn_model && width >= MODEL_MIN_WIDTH,
            calls: if width >= CALLS_MIN_WIDTH {
                split_column(&turns, calls_parts).map(|c| raise_to_floor(c, floors.calls))
            } else {
                None
            },
            fails: if width >= CALLS_MIN_WIDTH {
                split_column(&turns, fails_parts).map(|c| raise_to_floor(c, floors.fails))
            } else {
                None
            },
            compacts: if width >= CALLS_MIN_WIDTH {
                split_column(&turns, compacts_parts).map(|c| raise_to_floor(c, floors.compacts))
            } else {
                None
            },
            duration_width: max_cell_width(&turns, |t| format_span_ms(t.duration_ms))
                .max(DURATION_MIN_W)
                .max(floors.duration_width),
        }
    }

    /// The floors these columns establish for later frames. A column absent
    /// from the screen keeps the floor it had, so a later frame that shows it
    /// again does not shrink it.
    fn floors(&self, previous: ColumnFloors) -> ColumnFloors {
        let split = |col: &Option<SplitColumn>, prior: SplitFloors| match col {
            Some(c) => SplitFloors {
                number: c.number,
                unit: c.unit,
            },
            None => prior,
        };
        ColumnFloors {
            label_width: self.label_width,
            in_width: self.in_width,
            out_width: self.out_width,
            duration_width: self.duration_width,
            cached: split(&self.cached, previous.cached),
            calls: split(&self.calls, previous.calls),
            fails: split(&self.fails, previous.fails),
            compacts: split(&self.compacts, previous.compacts),
        }
    }

    /// Both token counts, or an em dash for a count the turn never reported,
    /// each figure right-aligned in its own subcolumn.
    fn tokens_cell(&self, t: &TrajectoryTurn) -> String {
        format!(
            "{:>in_w$} in {:>out_w$} out",
            tokens_or_dash(t.tokens_in),
            tokens_or_dash(t.tokens_out),
            in_w = self.in_width,
            out_w = self.out_width,
        )
    }
}

/// The body lines for one turn: a context-cleared separator when the log
/// carries one, then the row itself. The separator is a label rather than a
/// row, so it never takes a cursor position.
///
/// Padding counts display columns, not characters: a wide glyph would otherwise
/// shift every column after it. A truncated cell is capped two columns below its
/// width, because the truncation spends one of them on the ellipsis and the next
/// cell needs the other as its gap.
pub(super) fn turn_row(
    t: &TrajectoryTurn,
    selected: bool,
    cols: &TurnColumns,
    now_secs: u64,
) -> Vec<Line<'static>> {
    let set = detect_glyph_set();
    let prefix = if selected {
        set.timeline_cursor()
    } else {
        "  "
    };
    let mut out = Vec::new();
    for boundary in &t.boundary_before {
        out.push(boundary_line(boundary, now_secs));
    }
    let mut spans = vec![
        sp(prefix, Color::Cyan),
        sp(pad(&format!("T{}", t.n), cols.label_width), Color::Cyan),
        sp(
            pad(&truncate_width(&t.title, TURN_TITLE_W - 2), TURN_TITLE_W),
            Color::White,
        ),
        sp(pad(&cols.tokens_cell(t), cols.tokens_width), Color::Gray),
    ];
    if let Some(col) = &cols.cached {
        let (number, unit) = cached_parts(t);
        spans.push(sp(split_cell(&number, &unit, col), Color::Indexed(208)));
    }
    if cols.model {
        spans.push(sp(
            pad(&model_cell(t, MODEL_W - 2), MODEL_W),
            Color::DarkGray,
        ));
    }
    if let Some(col) = &cols.calls {
        let (number, unit) = calls_parts(t);
        spans.push(sp(split_cell(&number, &unit, col), Color::Gray));
    }
    if let Some(col) = &cols.fails {
        let (number, unit) = fails_parts(t);
        spans.push(sp(
            split_cell(&number, &unit, col),
            if t.tool_fail > 0 {
                Color::Red
            } else {
                Color::DarkGray
            },
        ));
    }
    if let Some(col) = &cols.compacts {
        let (number, unit) = compacts_parts(t);
        spans.push(sp(split_cell(&number, &unit, col), Color::DarkGray));
    }
    let mut duration = pad_start(&format_span_ms(t.duration_ms), cols.duration_width);
    if t.success {
        spans.push(sp(duration, Color::Gray));
    } else {
        duration.push(' ');
        spans.push(sp(duration, Color::Gray));
        spans.push(sp(set.gate_blocked(), Color::Red));
    }
    out.push(if selected {
        selected_row(line(spans))
    } else {
        line(spans)
    });
    out
}

/// Level 0: session summary header + turn list body. The cursor selects a row
/// (a turn or a background event); Enter drills into the focused turn.
#[expect(clippy::too_many_lines, reason = "long by design, kept whole")]
pub(super) fn draw_turn_list(
    state: &TrajectoryPaneState,
    traj: &TrajectoryView,
    cursor: usize,
    area: Rect,
) -> (
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    Vec<Line<'static>>,
    BodyScroll,
) {
    // A leading tilde marks a total that is a lower bound rather than the
    // full session cost: a child or recap that made calls but reported no
    // usage leaves its spend absent, so the shown sum understates. A turn
    // interrupted before the model answered spent nothing and does not mark
    // the total partial.
    let partial = !traj.usage_provenance.input_reported;
    let tokens_summary = match (traj.tokens_in, traj.tokens_out) {
        (Some(tin), Some(tout)) => format!(
            "{}{} in {} out",
            if partial { "~" } else { "" },
            format_tokens(tin as u64),
            format_tokens(tout as u64)
        ),
        (Some(tin), None) => format!(
            "{}{} in",
            if partial { "~" } else { "" },
            format_tokens(tin as u64)
        ),
        (None, Some(tout)) => format!(
            "{}{} out",
            if partial { "~" } else { "" },
            format_tokens(tout as u64)
        ),
        (None, None) => "—".to_string(),
    };
    // The header reads the same derivation as the rows below it, at the same
    // precision. A page whose header says a hundred percent while its own row
    // says 99.9 is telling the reader two different things about one turn.
    let cache_hit_str = match (traj.cache_read, traj.tokens_in) {
        (Some(c), Some(tin)) => traj
            .usage_provenance
            .cache_hit_display_pct(c, tin as u64)
            .map(|pct| format!(" · cache hit {pct:.1}%"))
            .unwrap_or_default(),
        _ => String::new(),
    };
    // The header states the session's turn count, not how the window is
    // sliding. The loaded-turn counts behind it are an internal paging detail,
    // and showing them made the number flicker as the user scrolled. A session
    // that has recorded nothing yet keeps the model line alone instead of
    // printing zero counters for turns, calls, failures, and elapsed time.
    let empty_session =
        traj.total_turns == 0 && traj.tokens_in.is_none() && traj.tokens_out.is_none();
    let mut header_spans = Vec::new();
    if !empty_session {
        header_spans.push(sp(count_label(traj.total_turns, "turn"), Color::Cyan));
        // A session with no token figures drops the tokens segment and its
        // separator rather than printing a placeholder dash between the turns
        // and the call count.
        if traj.tokens_in.is_some() || traj.tokens_out.is_some() {
            header_spans.push(sp(" · ", Color::DarkGray));
            header_spans.push(sp(tokens_summary, Color::Gray));
            header_spans.push(sp(cache_hit_str, Color::Indexed(208)));
        }
        if traj.tool_calls > 0 {
            header_spans.push(sp(
                format!(" · {}", count_label(traj.tool_calls, "call")),
                Color::Gray,
            ));
        }
        if traj.failures > 0 {
            header_spans.push(sp(
                format!(" · {}", count_label(traj.failures, "fail")),
                Color::Red,
            ));
        }
        if traj.duration_ms.is_some_and(|ms| ms > 0) {
            header_spans.push(sp(
                format!(" · total {}", session_span_label(traj.duration_ms)),
                Color::Gray,
            ));
        }
    }
    let mut header = Vec::new();
    if !header_spans.is_empty() {
        header.push(line(header_spans));
    }
    if traj.skipped_records > 0 {
        header.push(line(vec![sp(
            format!(
                "  {} skipped",
                count_label(traj.skipped_records, "unreadable record")
            ),
            Color::Yellow,
        )]));
    }
    let mut timing_spans = Vec::new();
    if !empty_session {
        if let Some(avg) = traj.timing.ttft_avg_ms {
            timing_spans.push(sp(
                format!("TTFT avg {}", format_span_ms(avg)),
                Color::DarkGray,
            ));
        }
        if let Some(p95) = traj.timing.ttft_p95_ms {
            if !timing_spans.is_empty() {
                timing_spans.push(sp(" · ", Color::DarkGray));
            }
            timing_spans.push(sp(format!("p95 {}", format_span_ms(p95)), Color::DarkGray));
        }
        if let Some(p99) = traj.timing.ttft_p99_ms {
            if !timing_spans.is_empty() {
                timing_spans.push(sp(" · ", Color::DarkGray));
            }
            timing_spans.push(sp(format!("p99 {}", format_span_ms(p99)), Color::DarkGray));
        }
        if let Some(tps) = traj.timing.decode_tok_per_sec {
            if !timing_spans.is_empty() {
                timing_spans.push(sp(" · ", Color::DarkGray));
            }
            timing_spans.push(sp(format!("decode {:.1} tok/s", tps), Color::DarkGray));
        }
    }
    if !timing_spans.is_empty() {
        timing_spans.push(sp(format!(" · {}", traj.model), Color::DarkGray));
        header.push(line(timing_spans));
    } else {
        header.push(line(vec![sp(traj.model.clone(), Color::DarkGray)]));
    }
    header.push(blank());
    // Per-turn model/effort attribution: render only when the session saw
    // ≥2 distinct model ids (otherwise every row would repeat the same id
    // — noise, not signal). When ≥2, each turn that used a model shows them.
    // From the session's own model count, not from the rows in hand: a window
    // holding one model would otherwise hide the column on a session that
    // switched, while the header says how many it used.
    let show_per_turn_model = traj.models_used >= 2;
    let mut body = Vec::new();
    let mut row_lines = Vec::new();
    let mut sel_line = 0usize;
    // A read that has not landed is its own state. Rendering an empty list
    // would say the session has no turns, which is false while the read is
    // still running or failed.
    match traj.state {
        // Nothing truthful to list yet, so the body says so instead of showing
        // an empty table.
        TrajectoryViewState::Loading => {
            state.set_visible_rows(0);
            body.push(line(vec![sp("  loading trajectory...", Color::DarkGray)]));
            return (
                header,
                body,
                vec![blank(), key_hint(&[(KeyLabel::Esc, ActionLabel::Back)])],
                BodyScroll::Cursor(0),
            );
        }
        TrajectoryViewState::Failed => {
            state.set_visible_rows(0);
            body.push(line(vec![sp(
                "  could not read trajectory history",
                Color::Red,
            )]));
            return (
                header,
                body,
                vec![blank(), key_hint(&[(KeyLabel::Esc, ActionLabel::Back)])],
                BodyScroll::Cursor(0),
            );
        }
        // More turns are on their way. The rows already loaded stay where they
        // are: no loading line is inserted, so every turn row keeps its screen
        // position while the append runs.
        TrajectoryViewState::LoadingMore => {}
        // A session that has run nothing yet is ready and empty, which is a
        // fact about the session rather than a read still running: say so
        // instead of leaving an area under the header that reads as a load
        // failure.
        TrajectoryViewState::Ready => {
            if traj.rows.is_empty() {
                body.push(line(vec![sp("  no turns recorded yet", Color::DarkGray)]));
            }
        }
    }
    let clamped = cursor.min(traj.rows.len().saturating_sub(1));
    let now_secs = now_epoch_secs();
    let width = area.width as usize;
    let floors = state.column_floors(area.width, traj.history_generation);
    let cols = TurnColumns::for_rows(&traj.rows, width, show_per_turn_model, floors);
    state.note_column_floors(cols.floors(floors));
    let cursor_mark = detect_glyph_set().timeline_cursor();
    for (i, row) in traj.rows.iter().enumerate() {
        let sel = i == clamped;
        let prefix = if sel { cursor_mark } else { "  " };
        match row {
            TrajectoryRow::Turn(t) => {
                let extra = turn_row(t, sel, &cols, now_secs);
                row_lines.push(body.len() + extra.len().saturating_sub(1));
                for line in extra {
                    body.push(line);
                }
                // The selected row's body line is taken after any separator, so
                // the scroll offset follows the row the user actually sees.
                if sel {
                    sel_line = body.len() - 1;
                }
            }
            TrajectoryRow::Bg(bg) => {
                if sel {
                    sel_line = body.len();
                }
                row_lines.push(body.len());
                body.push(line(vec![
                    sp(prefix, Color::Cyan),
                    sp("[bg] ", Color::DarkGray),
                    sp(format!("{:8} ", bg.kind), Color::DarkGray),
                    sp(truncate_width(&bg.summary, 50), Color::DarkGray),
                    sp(
                        format!("  {}", format_span_ms(bg.duration_ms)),
                        Color::DarkGray,
                    ),
                ]));
            }
        }
    }
    let footer_len = 2usize;
    let body_room = (area.height as usize).saturating_sub(header.len() + footer_len);
    let window = BodyScroll::Cursor(sel_line);
    let scroll = window.resolve(body.len(), body_room);
    let visible_end = (scroll + body_room).min(body.len());
    let visible_rows = row_lines
        .iter()
        .filter(|&&line| line >= scroll && line < visible_end)
        .count();
    state.set_visible_rows(visible_rows);
    let pageable = traj.rows.len() > visible_rows || traj.hidden_turns > 0 || traj.newer_hidden > 0;
    let mut hints = vec![
        (KeyLabel::UpDown, ActionLabel::Select),
        (KeyLabel::HomeEnd, ActionLabel::Scroll),
    ];
    if pageable {
        hints.push((KeyLabel::LeftRight, ActionLabel::Page));
    }
    hints.push((KeyLabel::Enter, ActionLabel::Open));
    hints.push((KeyLabel::Esc, ActionLabel::Close));
    let footer = vec![blank(), key_hint(&hints)];
    (header, body, footer, window)
}
