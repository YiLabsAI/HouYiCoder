//! Level-1 record filters, issue jumps, and the one-line overview for turns
//! that exceed a single viewport.
//!
//! Every count shown here is derived from the same per-row facts the turn row
//! sums: a row's failures, whether a hook blocked it, and its duration against
//! the turn's slow threshold. The fails figure on a turn row and the fails
//! filter of its detail are therefore one number.

use houyicoder_platform::desktop::glyphs::{GlyphSet, detect_glyph_set};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::view::navigation::ActionLabel;

use super::state::RecordFilter;
use super::{RecordOutcome, TrajectoryRecord, TrajectoryRecordKind, sp, truncate_width};

/// Minimum duration (in milliseconds) before a record qualifies for the slow
/// filter, paired with the turn's p95 duration so fast turns stay uncluttered.
const SLOW_FLOOR_MS: u64 = 5_000;

/// Background of the overview columns whose rows are on screen, a step
/// darker than the selected row's so the two never read as one mark.
const VIEWPORT_BG: Color = Color::Indexed(236);

/// Overview heights from empty to full, in the rich glyph set and in plain
/// ASCII for terminals that cannot draw block elements.
const RICH_LEVELS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const ASCII_LEVELS: [char; 9] = [' ', '.', ':', '-', '=', '+', '*', '#', '@'];

/// The per-turn facts every filter reads, computed once per frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TurnFacts {
    /// Duration at or above which a row is slow.
    pub slow_ms: u64,
    /// Failures summed over the rows, the figure the turn row states.
    pub failures: usize,
    /// Rows that carry at least one failure.
    pub failed_rows: usize,
    /// Rows a policy hook blocked.
    pub blocked_rows: usize,
    /// Rows for a context compaction.
    pub compacted_rows: usize,
    /// Rows representing delegated subagent runs.
    pub agent_rows: usize,
    /// Rows at or above the slow threshold.
    pub slow_rows: usize,
}

impl TurnFacts {
    /// Fold the facts of one turn's rows.
    pub(crate) fn of(records: &[TrajectoryRecord]) -> Self {
        let slow_ms = slow_threshold_ms(records);
        let mut facts = Self {
            slow_ms,
            failures: 0,
            failed_rows: 0,
            blocked_rows: 0,
            compacted_rows: 0,
            agent_rows: 0,
            slow_rows: 0,
        };
        for record in records {
            facts.failures += record.failures;
            facts.failed_rows += usize::from(record.failures > 0);
            facts.blocked_rows += usize::from(record.outcome == RecordOutcome::Blocked);
            facts.compacted_rows += usize::from(record.kind == TrajectoryRecordKind::Compaction);
            facts.agent_rows += usize::from(record.kind == TrajectoryRecordKind::Agent);
            facts.slow_rows += usize::from(is_slow(record, slow_ms));
        }
        facts
    }

    /// Whether any row is worth an issue jump: a failure or a blocked call.
    fn has_issues(&self) -> bool {
        self.failed_rows > 0 || self.blocked_rows > 0
    }
}

/// Whether a row belongs to a filter.
fn matches(record: &TrajectoryRecord, filter: RecordFilter, facts: &TurnFacts) -> bool {
    match filter {
        RecordFilter::All => true,
        RecordFilter::Failed => record.failures > 0,
        RecordFilter::Blocked => record.outcome == RecordOutcome::Blocked,
        RecordFilter::Compacted => record.kind == TrajectoryRecordKind::Compaction,
        RecordFilter::Agents => record.kind == TrajectoryRecordKind::Agent,
        RecordFilter::Slow => is_slow(record, facts.slow_ms),
    }
}

/// Whether a row is an issue a Left/Right jump stops at.
fn is_issue(record: &TrajectoryRecord) -> bool {
    record.failures > 0 || record.outcome == RecordOutcome::Blocked
}

fn is_slow(record: &TrajectoryRecord, slow_ms: u64) -> bool {
    record.duration_ms >= slow_ms
}

/// Label for the Left/Right hint: issues when the turn has any, else the slow
/// rows the jump falls back to.
pub(crate) fn jump_target_label(facts: &TurnFacts) -> ActionLabel {
    if facts.has_issues() {
        ActionLabel::NextIssue
    } else {
        ActionLabel::NextSlow
    }
}

/// Format a non-negative count with ASCII thousands separators.
pub(crate) fn format_count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Duration threshold for the slow filter: max(5s, p95 of measured spans).
fn slow_threshold_ms(records: &[TrajectoryRecord]) -> u64 {
    let mut spans: Vec<u64> = records
        .iter()
        .map(|r| r.duration_ms)
        .filter(|d| *d > 0)
        .collect();
    if spans.is_empty() {
        return SLOW_FLOOR_MS;
    }
    let idx = ((spans.len() * 95).div_ceil(100))
        .saturating_sub(1)
        .min(spans.len() - 1);
    let (_, p95, _) = spans.select_nth_unstable(idx);
    (*p95).max(SLOW_FLOOR_MS)
}

/// The filters that hold at least one row for this turn, in Tab order.
fn available_filters(facts: &TurnFacts) -> Vec<RecordFilter> {
    let mut out = vec![RecordFilter::All];
    if facts.failed_rows > 0 {
        out.push(RecordFilter::Failed);
    }
    if facts.blocked_rows > 0 {
        out.push(RecordFilter::Blocked);
    }
    if facts.compacted_rows > 0 {
        out.push(RecordFilter::Compacted);
    }
    if facts.slow_rows > 0 {
        out.push(RecordFilter::Slow);
    }
    if facts.agent_rows > 0 {
        out.push(RecordFilter::Agents);
    }
    out
}

/// Original indices of the rows a filter keeps, in log order.
pub(crate) fn visible_indices(
    records: &[TrajectoryRecord],
    filter: RecordFilter,
    facts: &TurnFacts,
) -> Vec<usize> {
    records
        .iter()
        .enumerate()
        .filter_map(|(i, r)| matches(r, filter, facts).then_some(i))
        .collect()
}

/// Switch filters while keeping the cursor on the same underlying record, or
/// on the next one the target filter keeps when it drops that record.
pub(crate) fn cycle_filter(
    records: &[TrajectoryRecord],
    current: RecordFilter,
    cursor: usize,
    forward: bool,
) -> (RecordFilter, usize) {
    let facts = TurnFacts::of(records);
    let filters = available_filters(&facts);
    if filters.len() <= 1 {
        return (
            RecordFilter::All,
            cursor.min(records.len().saturating_sub(1)),
        );
    }
    let current_visible = visible_indices(records, current, &facts);
    let anchor_orig = current_visible
        .get(cursor.min(current_visible.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0);
    let pos = filters.iter().position(|l| *l == current).unwrap_or(0);
    let next_pos = if forward {
        (pos + 1) % filters.len()
    } else {
        (pos + filters.len() - 1) % filters.len()
    };
    let next_filter = filters[next_pos];
    let next_visible = visible_indices(records, next_filter, &facts);
    let next_cursor = next_visible
        .iter()
        .position(|orig| *orig >= anchor_orig)
        .unwrap_or_else(|| next_visible.len().saturating_sub(1));
    (next_filter, next_cursor)
}

/// Jump to the previous or next issue inside the active filter, or the
/// previous or next slow row when the turn has no issue, clamping at both ends.
pub(crate) fn jump_anomaly(
    records: &[TrajectoryRecord],
    filter: RecordFilter,
    cursor: usize,
    forward: bool,
) -> usize {
    let facts = TurnFacts::of(records);
    let visible = visible_indices(records, filter, &facts);
    if visible.is_empty() {
        return 0;
    }
    let clamped = cursor.min(visible.len() - 1);
    let issues = facts.has_issues();
    let target = |orig: usize| {
        if issues {
            is_issue(&records[orig])
        } else {
            is_slow(&records[orig], facts.slow_ms)
        }
    };
    let found = if forward {
        (clamped + 1..visible.len()).find(|&idx| target(visible[idx]))
    } else {
        (0..clamped).rev().find(|&idx| target(visible[idx]))
    };
    found.unwrap_or(clamped)
}

/// Semantic colour of a filter label. Filters that share an overview column
/// take that column's colour so a tab and its bucket read as one mark; agents
/// has no overview column of its own.
fn filter_color(filter: RecordFilter) -> Color {
    match filter {
        RecordFilter::All => Color::Gray,
        RecordFilter::Failed => Color::Red,
        RecordFilter::Blocked => Color::Yellow,
        RecordFilter::Compacted => Color::Magenta,
        RecordFilter::Slow => Color::White,
        RecordFilter::Agents => Color::LightCyan,
    }
}

/// Colour of the active filter's bracketed label: plain all reads cyan so it
/// stays distinct from the dimmed inactive labels.
fn active_color(filter: RecordFilter) -> Color {
    if filter == RecordFilter::All {
        Color::Cyan
    } else {
        filter_color(filter)
    }
}

fn filter_labels(records_len: usize, facts: &TurnFacts) -> Vec<(RecordFilter, String, Color)> {
    let mut labels: Vec<(RecordFilter, String, Color)> = vec![(
        RecordFilter::All,
        format!("all {}", format_count(records_len)),
        filter_color(RecordFilter::All),
    )];
    if facts.failed_rows > 0 {
        labels.push((
            RecordFilter::Failed,
            format!("fails {}", format_count(facts.failures)),
            filter_color(RecordFilter::Failed),
        ));
    }
    if facts.blocked_rows > 0 {
        labels.push((
            RecordFilter::Blocked,
            format!("blocked {}", format_count(facts.blocked_rows)),
            filter_color(RecordFilter::Blocked),
        ));
    }
    if facts.compacted_rows > 0 {
        labels.push((
            RecordFilter::Compacted,
            format!("compact {}", format_count(facts.compacted_rows)),
            filter_color(RecordFilter::Compacted),
        ));
    }
    if facts.slow_rows > 0 {
        labels.push((
            RecordFilter::Slow,
            format!("slow {}", format_count(facts.slow_rows)),
            filter_color(RecordFilter::Slow),
        ));
    }
    if facts.agent_rows > 0 {
        labels.push((
            RecordFilter::Agents,
            format!("agents {}", format_count(facts.agent_rows)),
            filter_color(RecordFilter::Agents),
        ));
    }
    labels
}

/// The filter labels on the left and the selected row's position on the
/// right, e.g. "  [all 3,032] · fails 60 · blocked 23 · slow 145   45 / 3,032".
///
/// The fails label counts failures, the figure the turn row states; the
/// position counts rows in the active filter, so it moves by one per Up/Down.
pub(crate) fn filter_status_line(
    records: &[TrajectoryRecord],
    facts: &TurnFacts,
    active: RecordFilter,
    cursor: usize,
    view_len: usize,
    width: u16,
) -> Line<'static> {
    let labels = filter_labels(records.len(), facts);

    let mut spans = vec![sp("  ", Color::DarkGray)];
    let mut left_w = 2usize;
    for (idx, (filter, label, color)) in labels.into_iter().enumerate() {
        if idx > 0 {
            spans.push(sp(" · ", Color::DarkGray));
            left_w += 3;
        }
        let (text, style) = if filter == active {
            (
                format!("[{label}]"),
                Style::default()
                    .fg(active_color(filter))
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (label, Style::default().fg(color))
        };
        left_w += UnicodeWidthStr::width(text.as_str());
        spans.push(Span::styled(text, style));
    }

    let position = if view_len == 0 {
        "0 / 0".to_string()
    } else {
        format!(
            "{} / {}",
            format_count(cursor.min(view_len - 1) + 1),
            format_count(view_len)
        )
    };
    let right_w = UnicodeWidthStr::width(position.as_str());
    let width = width as usize;
    if left_w + right_w + 1 > width {
        let active_label = match active {
            RecordFilter::All => "[all]",
            RecordFilter::Failed => "[fails]",
            RecordFilter::Blocked => "[blocked]",
            RecordFilter::Compacted => "[compact]",
            RecordFilter::Agents => "[agents]",
            RecordFilter::Slow => "[slow]",
        };
        let active_color = active_color(active);
        let label_w = UnicodeWidthStr::width(active_label);
        if label_w + right_w < width {
            return Line::from(vec![
                sp(active_label, active_color),
                sp(" ".repeat(width - label_w - right_w), Color::DarkGray),
                sp(position, Color::Gray),
            ]);
        }
        return Line::from(sp(truncate_width(&position, width), Color::Gray));
    }
    spans.push(sp(" ".repeat(width - left_w - right_w), Color::DarkGray));
    spans.push(sp(position, Color::Gray));
    Line::from(spans)
}

/// One bucket of the overview: the rows it covers, folded.
#[derive(Clone, Copy, Default)]
struct Bucket {
    longest_ms: u64,
    failed: bool,
    blocked: bool,
    compacted: bool,
    slow: bool,
    in_view: bool,
    selected: bool,
}

/// The one-line overview of the whole turn, in row order.
///
/// Each column folds a run of rows. Its height is the longest row in the run
/// on a square-root scale, so the expensive calls stand out as peaks; its colour is the
/// most telling fact in the run (a compaction, then a failure, then a blocked
/// call, then a slow row), so a fact that is rare in the turn is never
/// averaged away; a turn compacts a few times, so its boundaries outrank the
/// failures around them. The columns whose rows are on screen share a background, and
/// the column holding the selected row is drawn inverted, so a jump shows on
/// the overview as well as in the list.
pub(crate) fn overview_line(
    records: &[TrajectoryRecord],
    facts: &TurnFacts,
    on_screen: &[usize],
    selected: Option<usize>,
    width: u16,
) -> Option<Line<'static>> {
    if width < 40 || records.is_empty() {
        return None;
    }
    let n = records.len();
    let columns = (width as usize - 4).min(n);
    let bucket_of = |idx: usize| idx * columns / n;

    let mut buckets = vec![Bucket::default(); columns];
    for (index, record) in records.iter().enumerate() {
        let b = &mut buckets[bucket_of(index)];
        b.longest_ms = b.longest_ms.max(record.duration_ms);
        b.failed |= record.failures > 0;
        b.blocked |= record.outcome == RecordOutcome::Blocked;
        b.compacted |= record.kind == TrajectoryRecordKind::Compaction;
        b.slow |= is_slow(record, facts.slow_ms);
    }
    for index in on_screen.iter().copied().filter(|&index| index < n) {
        buckets[bucket_of(index)].in_view = true;
    }
    if let Some(index) = selected.filter(|&index| index < n) {
        buckets[bucket_of(index)].selected = true;
    }

    let levels = match detect_glyph_set() {
        GlyphSet::Rich => &RICH_LEVELS,
        GlyphSet::Safe | GlyphSet::Console => &ASCII_LEVELS,
    };
    let longest = buckets.iter().map(|b| b.longest_ms).max().unwrap_or(0) as f64;
    let mut spans = vec![sp("  ", Color::DarkGray)];
    for bucket in &buckets {
        // A square-root scale keeps a call of a few seconds low and lets the
        // calls that took minutes stand out; the floor is one step, so a run
        // of instant rows still draws a baseline the eye can follow.
        let level = if longest > 0.0 {
            ((bucket.longest_ms as f64 / longest).sqrt() * 8.0).ceil() as usize
        } else {
            0
        }
        .clamp(1, 8);
        let fg = if bucket.compacted {
            Color::Magenta
        } else if bucket.failed {
            Color::Red
        } else if bucket.blocked {
            Color::Yellow
        } else if bucket.slow {
            Color::White
        } else {
            Color::DarkGray
        };
        let style = if bucket.selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else if bucket.in_view {
            Style::default().fg(fg).bg(VIEWPORT_BG)
        } else {
            Style::default().fg(fg)
        };
        spans.push(Span::styled(levels[level].to_string(), style));
    }
    Some(Line::from(spans))
}
