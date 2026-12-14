//! Level-1 filter lenses, anomaly jumps, and single-line heatmap navigation for
//! turns that exceed a single viewport.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::state::DetailLens;
use super::{RecordOutcome, TrajectoryRecord, TrajectoryRecordKind, sp};

/// Minimum duration (in milliseconds) before a record qualifies for the slow
/// lens, paired with the turn's p95 duration so fast turns stay uncluttered.
const SLOW_FLOOR_MS: u64 = 5_000;

/// Label for Left/Right jump hint based on whether the turn has failures.
pub(crate) fn jump_target_label(records: &[TrajectoryRecord]) -> &'static str {
    if records.iter().any(|r| r.outcome == RecordOutcome::Failed) {
        "next fail"
    } else {
        "milestone"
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

/// Duration threshold for the slow lens: max(5s, p95 of measured spans).
pub(crate) fn slow_threshold_ms(records: &[TrajectoryRecord]) -> u64 {
    let mut spans: Vec<u64> = records
        .iter()
        .map(|r| r.duration_ms)
        .filter(|d| *d > 0)
        .collect();
    if spans.is_empty() {
        return SLOW_FLOOR_MS;
    }
    spans.sort_unstable();
    let idx = ((spans.len() * 95).div_ceil(100))
        .saturating_sub(1)
        .min(spans.len() - 1);
    spans[idx].max(SLOW_FLOOR_MS)
}

/// Whether a record belongs in the slow/milestone lens.
pub(crate) fn is_slow_record(record: &TrajectoryRecord, threshold_ms: u64) -> bool {
    record.duration_ms >= threshold_ms
        || matches!(
            record.kind,
            TrajectoryRecordKind::Agent | TrajectoryRecordKind::Compaction
        )
}

/// Ordered lenses that hold at least one row for this turn.
pub(crate) fn available_lenses(records: &[TrajectoryRecord]) -> Vec<DetailLens> {
    let mut out = vec![DetailLens::All];
    if records.iter().any(|r| r.outcome == RecordOutcome::Failed) {
        out.push(DetailLens::Fails);
    }
    let thresh = slow_threshold_ms(records);
    if records.iter().any(|r| is_slow_record(r, thresh)) {
        out.push(DetailLens::Slow);
    }
    out
}

/// Original indices in records selected by the given lens, preserving
/// chronological order.
pub(crate) fn visible_indices(records: &[TrajectoryRecord], lens: DetailLens) -> Vec<usize> {
    match lens {
        DetailLens::All => (0..records.len()).collect(),
        DetailLens::Fails => records
            .iter()
            .enumerate()
            .filter_map(|(i, r)| (r.outcome == RecordOutcome::Failed).then_some(i))
            .collect(),
        DetailLens::Slow => {
            let thresh = slow_threshold_ms(records);
            records
                .iter()
                .enumerate()
                .filter_map(|(i, r)| is_slow_record(r, thresh).then_some(i))
                .collect()
        }
    }
}

/// Switch lenses while keeping the cursor anchored to the same underlying
/// record (or the nearest matching record when the target lens excludes it).
pub(crate) fn step_lens(
    records: &[TrajectoryRecord],
    current: DetailLens,
    cursor: usize,
    forward: bool,
) -> (DetailLens, usize) {
    let lenses = available_lenses(records);
    if lenses.len() <= 1 {
        return (DetailLens::All, cursor.min(records.len().saturating_sub(1)));
    }
    let current_visible = visible_indices(records, current);
    let anchor_orig = current_visible
        .get(cursor.min(current_visible.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0);
    let pos = lenses.iter().position(|l| *l == current).unwrap_or(0);
    let next_pos = if forward {
        (pos + 1) % lenses.len()
    } else {
        (pos + lenses.len() - 1) % lenses.len()
    };
    let next_lens = lenses[next_pos];
    let next_visible = visible_indices(records, next_lens);
    let next_cursor = next_visible
        .iter()
        .position(|orig| *orig >= anchor_orig)
        .unwrap_or_else(|| next_visible.len().saturating_sub(1));
    (next_lens, next_cursor)
}

/// Jump to the previous or next failure (or milestone when no record failed)
/// inside the active filtered view, clamping at both ends.
pub(crate) fn jump_anomaly(
    records: &[TrajectoryRecord],
    lens: DetailLens,
    cursor: usize,
    forward: bool,
) -> usize {
    let visible = visible_indices(records, lens);
    if visible.is_empty() {
        return 0;
    }
    let clamped = cursor.min(visible.len() - 1);
    let has_fails = visible
        .iter()
        .any(|orig| records[*orig].outcome == RecordOutcome::Failed);
    let matches_target = |orig: usize| {
        if has_fails {
            records[orig].outcome == RecordOutcome::Failed
        } else {
            matches!(
                records[orig].kind,
                TrajectoryRecordKind::Agent | TrajectoryRecordKind::Compaction
            )
        }
    };
    if forward {
        visible
            .iter()
            .enumerate()
            .skip(clamped + 1)
            .find(|(_, orig)| matches_target(**orig))
            .map(|(idx, _)| idx)
            .unwrap_or(clamped)
    } else {
        visible[..clamped]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, orig)| matches_target(**orig))
            .map(|(idx, _)| idx)
            .unwrap_or(clamped)
    }
}

/// Single-line lens bar: active lens indicators left, 1-based visible range
/// right-aligned to the pane width.
pub(crate) fn lens_bar_line(
    records: &[TrajectoryRecord],
    active: DetailLens,
    vis_start: usize,
    vis_end: usize,
    view_len: usize,
    width: u16,
) -> Line<'static> {
    let fail_count = records
        .iter()
        .filter(|r| r.outcome == RecordOutcome::Failed)
        .count();
    let thresh = slow_threshold_ms(records);
    let slow_count = records.iter().filter(|r| is_slow_record(r, thresh)).count();

    let mut chips: Vec<(DetailLens, String)> = vec![(
        DetailLens::All,
        format!("all {}", format_count(records.len())),
    )];
    if fail_count > 0 {
        chips.push((
            DetailLens::Fails,
            format!("fails {}", format_count(fail_count)),
        ));
    }
    if slow_count > 0 {
        chips.push((
            DetailLens::Slow,
            format!("slow {}", format_count(slow_count)),
        ));
    }

    let mut spans = vec![sp("  ", Color::DarkGray)];
    let mut left_w = 2usize;
    for (idx, (lens, label)) in chips.into_iter().enumerate() {
        if idx > 0 {
            spans.push(sp(" · ", Color::DarkGray));
            left_w += 3;
        }
        let text = if lens == active {
            format!("[{label}]")
        } else {
            label
        };
        left_w += UnicodeWidthStr::width(text.as_str());
        let color = if lens == active {
            Color::Cyan
        } else if lens == DetailLens::Fails {
            Color::Red
        } else {
            Color::DarkGray
        };
        spans.push(sp(text, color));
    }

    let range_text = if view_len == 0 {
        "0 / 0".to_string()
    } else {
        format!(
            "{}–{} / {}",
            format_count(vis_start + 1),
            format_count(vis_end),
            format_count(view_len)
        )
    };
    let right_w = UnicodeWidthStr::width(range_text.as_str());
    let pad_w = (width as usize).saturating_sub(left_w + right_w + 1);
    if pad_w > 0 {
        spans.push(sp(" ".repeat(pad_w), Color::DarkGray));
    } else {
        spans.push(sp(" ", Color::DarkGray));
    }
    spans.push(sp(range_text, Color::Gray));
    Line::from(spans)
}

/// Single-line density and anomaly heatmap spanning all records in record-index
/// order. Each bucket keeps the highest-priority signal so sparse failures are
/// never diluted, and overlays the visible viewport span in cyan.
pub(crate) fn heatmap_line(
    records: &[TrajectoryRecord],
    vis_orig_start: usize,
    vis_orig_end: usize,
    width: u16,
) -> Option<Line<'static>> {
    if width < 40 || records.is_empty() {
        return None;
    }
    let buckets = (width as usize).saturating_sub(4).clamp(16, 96);
    let n = records.len();
    let bucket_for = |orig_idx: usize| -> usize { ((orig_idx * buckets) / n).min(buckets - 1) };
    let vb_start = bucket_for(vis_orig_start.min(n - 1));
    let vb_end = bucket_for(vis_orig_end.min(n - 1)).max(vb_start);

    let mut bucket_dur = Vec::with_capacity(buckets);
    let mut bucket_has_fail = Vec::with_capacity(buckets);
    let mut bucket_has_compact = Vec::with_capacity(buckets);
    let mut bucket_has_agent = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let lo = (b * n) / buckets;
        let hi = (((b + 1) * n) / buckets).max(lo + 1).min(n);
        let slice = &records[lo..hi];
        let max_d = slice.iter().map(|r| r.duration_ms).max().unwrap_or(0);
        bucket_dur.push(max_d);
        bucket_has_fail.push(slice.iter().any(|r| r.outcome == RecordOutcome::Failed));
        bucket_has_compact.push(
            slice
                .iter()
                .any(|r| r.kind == TrajectoryRecordKind::Compaction),
        );
        bucket_has_agent.push(slice.iter().any(|r| r.kind == TrajectoryRecordKind::Agent));
    }

    let mut sorted_durs = bucket_dur.clone();
    sorted_durs.sort_unstable();
    let p90 = sorted_durs[(sorted_durs.len() * 9 / 10).min(sorted_durs.len() - 1)];
    let hot_floor = p90.max(2_000);
    let mid_floor = 250u64;

    let mut spans = vec![sp("  ▐", Color::DarkGray)];
    for b in 0..buckets {
        let in_view = b >= vb_start && b <= vb_end;
        let (ch, mut style) = if bucket_has_fail[b] {
            ('┃', Style::default().fg(Color::Red))
        } else if bucket_has_compact[b] {
            ('│', Style::default().fg(Color::Yellow))
        } else if in_view {
            (
                '━',
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        } else if bucket_has_agent[b] || bucket_dur[b] >= hot_floor {
            ('▓', Style::default().fg(Color::Green))
        } else if bucket_dur[b] >= mid_floor {
            ('▒', Style::default().fg(Color::Gray))
        } else {
            ('░', Style::default().fg(Color::DarkGray))
        };
        if in_view && (bucket_has_fail[b] || bucket_has_compact[b]) {
            style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        }
        spans.push(Span::styled(ch.to_string(), style));
    }
    spans.push(sp("▌", Color::DarkGray));
    Some(Line::from(spans))
}
