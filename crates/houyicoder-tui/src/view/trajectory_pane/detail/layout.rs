//! Column widths, row composition, and the per-turn layout cache for the
//! level 1 timeline.
//!
//! The columns and the summary budget are decided once from the turn's
//! records and the terminal width, then shared by every row of the frame. The
//! cached layout also carries the active axis, the turn facts, and the visible
//! row indices, so one frame builds them once instead of once per pass.

use std::cell::Ref;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use unicode_width::UnicodeWidthStr;

use super::super::filter::visible_indices;
use super::*;
use crate::session::capabilities::model::ModelCapability;
use crate::state::{TrajectoryPaneState, TrajectoryTurnKey};

/// How a model id is shortened for the name column and for a switch label: the
/// catalog's display name when the host reported one, else the vendor-stripped
/// id.
pub(crate) struct ModelNames<'a> {
    capability: &'a ModelCapability,
}

impl<'a> ModelNames<'a> {
    pub(crate) fn new(capability: &'a ModelCapability) -> Self {
        Self { capability }
    }

    pub(super) fn short(&self, id: &str) -> String {
        match self
            .capability
            .entry_for_id(id)
            .and_then(|entry| entry.display_name.as_deref())
        {
            Some(name) if !name.chars().any(|c| c.is_whitespace()) && name.contains('/') => {
                display_model_id(name)
            }
            Some(name) => name.to_string(),
            None => display_model_id(id),
        }
    }

    /// A fingerprint over the catalog labels that decide column widths, so a
    /// layout cached while the catalog was empty is rebuilt once the labels
    /// arrive.
    pub(super) fn fingerprint(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.capability.catalog.entries.len().hash(&mut hasher);
        for entry in &self.capability.catalog.entries {
            entry.id.hash(&mut hasher);
            entry.label().hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// The content fingerprint of one turn's layout: the turn, a fingerprint over the
/// record fields the layout derives from, the terminal width, and the catalog
/// labels that shape the name column.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct TurnLayoutFingerprint {
    turn_key: TrajectoryTurnKey,
    records_fingerprint: u64,
    width: u16,
    catalog_fingerprint: u64,
}

impl TurnLayoutFingerprint {
    pub(super) fn new(
        turn_key: &TrajectoryTurnKey,
        records: &[TrajectoryRecord],
        width: u16,
        names: &ModelNames<'_>,
    ) -> Self {
        Self {
            turn_key: turn_key.clone(),
            records_fingerprint: record_fingerprint(records),
            width,
            catalog_fingerprint: names.fingerprint(),
        }
    }
}

fn outcome_code(outcome: RecordOutcome) -> u8 {
    match outcome {
        RecordOutcome::Ok => 0,
        RecordOutcome::Failed => 1,
        RecordOutcome::Pending => 2,
        RecordOutcome::Unknown => 3,
        RecordOutcome::Blocked => 4,
        RecordOutcome::Refused => 5,
        RecordOutcome::Stopped => 6,
    }
}

/// A fingerprint over every record field the layout, axis, and facts read, so
/// a same-length update to a turn rebuilds instead of serving a stale layout.
fn record_fingerprint(records: &[TrajectoryRecord]) -> u64 {
    let mut hasher = DefaultHasher::new();
    records.len().hash(&mut hasher);
    for record in records {
        record.kind.label().hash(&mut hasher);
        outcome_code(record.outcome).hash(&mut hasher);
        record.ordinal.hash(&mut hasher);
        record.name.hash(&mut hasher);
        record.summary.hash(&mut hasher);
        record.model_switch_from.hash(&mut hasher);
        record.start_ms.hash(&mut hasher);
        record.duration_ms.hash(&mut hasher);
        record.failures.hash(&mut hasher);
        record
            .timing
            .map(|t| (t.total_ms, t.ttft_ms, t.decode_ms))
            .hash(&mut hasher);
        record
            .usage
            .as_ref()
            .map(|u| (u.input, u.output, u.cache_read, u.cache_write))
            .hash(&mut hasher);
        record
            .storage
            .as_ref()
            .and_then(|stored| stored.block.as_ref())
            .map(|block| block.bytes)
            .hash(&mut hasher);
    }
    hasher.finish()
}

/// The cache key for one turn's layout: the content fingerprint plus the active
/// filter.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct TurnLayoutKey {
    fingerprint: TurnLayoutFingerprint,
    filter: RecordFilter,
}

impl TurnLayoutKey {
    pub(super) fn new(fingerprint: TurnLayoutFingerprint, filter: RecordFilter) -> Self {
        Self {
            fingerprint,
            filter,
        }
    }
}

/// One cached turn layout and the key it was built for.
pub(crate) struct TurnLayoutCache {
    key: TurnLayoutKey,
    layout: TurnLayout,
}

impl TrajectoryPaneState {
    /// The compact flag for a cached layout with this content fingerprint, or
    /// None when the cache holds a different fingerprint. A hit lets the frame
    /// decide whether navigation shows without rescanning the records.
    pub(super) fn cached_compact(&self, fingerprint: &TurnLayoutFingerprint) -> Option<bool> {
        let slot = self.turn_layout.borrow();
        slot.as_ref()
            .filter(|cached| cached.key.fingerprint == *fingerprint)
            .map(|cached| cached.layout.compact)
    }

    /// The turn layout for this key, built by the closure on a miss and served
    /// from the cache on a hit.
    pub(super) fn turn_layout(
        &self,
        key: TurnLayoutKey,
        build: impl FnOnce() -> TurnLayout,
    ) -> Ref<'_, TurnLayout> {
        let stale = match &*self.turn_layout.borrow() {
            Some(cached) => cached.key != key,
            None => true,
        };
        if stale {
            let layout = build();
            *self.turn_layout.borrow_mut() = Some(TurnLayoutCache { key, layout });
            #[cfg(test)]
            self.layout_build_count
                .set(self.layout_build_count.get() + 1);
        }
        // The slot was filled above on a miss and matched on a hit, so the
        // borrow always holds a layout.
        Ref::map(self.turn_layout.borrow(), |cached| {
            cached
                .as_ref()
                .map(|cached| &cached.layout)
                .expect("layout is stored before the borrow")
        })
    }

    /// How many times a turn layout has been built, for the cache tests.
    #[cfg(test)]
    pub(crate) fn layout_build_count(&self) -> u64 {
        self.layout_build_count.get()
    }
}

/// The column widths and the summary budget for one terminal width.
#[derive(Clone, Copy)]
pub(super) struct ColumnPlan {
    pub(super) compact: bool,
    pub(super) kind_w: usize,
    pub(super) dur_w: usize,
    pub(super) name_w: usize,
    pub(super) prefix_w: usize,
    pub(super) bar_area: usize,
    pub(super) summary_w: usize,
}

impl ColumnPlan {
    pub(super) fn of(records: &[TrajectoryRecord], names: &ModelNames<'_>, width: usize) -> Self {
        let kind_w = records
            .iter()
            .map(|ev| UnicodeWidthStr::width(kind_label_raw(ev).as_str()))
            .max()
            .unwrap_or(0)
            .clamp(TIMELINE_KIND_MIN_W, TIMELINE_KIND_MAX_W);
        let dur_w = records
            .iter()
            .map(|ev| UnicodeWidthStr::width(format_span_ms(ev.duration_ms).as_str()))
            .max()
            .unwrap_or(0)
            .clamp(TIMELINE_DUR_W - 1, 10);
        let name_cap = if width >= TIMELINE_NAME_WIDE_WIDTH {
            TIMELINE_NAME_WIDE_MAX_W
        } else {
            TIMELINE_NAME_MAX_W
        };
        let name_w = records
            .iter()
            .map(|ev| UnicodeWidthStr::width(name_cell(ev, names).as_str()))
            .max()
            .unwrap_or(0)
            .clamp(TIMELINE_NAME_MIN_W, name_cap);
        let prefix_w = 2 + kind_w + 1 + name_w + 1;
        let suffix_w = TIMELINE_GAP_W + (dur_w + 1) + TIMELINE_GAP_W;
        let remaining = width.saturating_sub(prefix_w + suffix_w);
        let compact = remaining < TIMELINE_COMPACT_W;
        let (bar_area, summary_w) = if compact {
            (0, 0)
        } else {
            let base_summary =
                (remaining / 2).clamp(TIMELINE_SUMMARY_FLOOR_W, TIMELINE_SUMMARY_CAP_W);
            let bar_area = (remaining - base_summary).min(TIMELINE_BAR_MAX_W);
            (bar_area, remaining - bar_area)
        };
        Self {
            compact,
            kind_w,
            dur_w,
            name_w,
            prefix_w,
            bar_area,
            summary_w,
        }
    }
}

/// Everything one level 1 frame needs for a turn: its column plan, its active
/// axis, its facts, and the original indices of the rows the filter keeps.
pub(super) struct TurnLayout {
    pub(super) compact: bool,
    pub(super) kind_w: usize,
    pub(super) dur_w: usize,
    pub(super) name_w: usize,
    pub(super) prefix_w: usize,
    pub(super) bar_area: usize,
    pub(super) summary_w: usize,
    pub(super) facts: TurnFacts,
    pub(super) axis: ActiveAxis,
    pub(super) visible: Vec<usize>,
}

impl TurnLayout {
    pub(super) fn build(
        records: &[TrajectoryRecord],
        plan: ColumnPlan,
        filter: RecordFilter,
    ) -> Self {
        let facts = TurnFacts::of(records);
        let visible = visible_indices(records, filter);
        let axis = ActiveAxis::new(records);
        Self {
            compact: plan.compact,
            kind_w: plan.kind_w,
            dur_w: plan.dur_w,
            name_w: plan.name_w,
            prefix_w: plan.prefix_w,
            bar_area: plan.bar_area,
            summary_w: plan.summary_w,
            facts,
            axis,
            visible,
        }
    }
}

/// The colour of a row's summary: an issue row reads in its outcome's colour,
/// the same colour as the filter label that counts it, so the label and the
/// rows it selects match at a glance.
fn summary_color(outcome: RecordOutcome) -> Color {
    match outcome {
        RecordOutcome::Failed | RecordOutcome::Blocked | RecordOutcome::Refused => {
            outcome_color(outcome)
        }
        RecordOutcome::Ok
        | RecordOutcome::Pending
        | RecordOutcome::Unknown
        | RecordOutcome::Stopped => Color::White,
    }
}

fn kind_label_raw(ev: &TrajectoryRecord) -> String {
    if ev.ordinal > 0 {
        format!("{} {}", ev.kind.label(), ev.ordinal)
    } else {
        ev.kind.label().to_string()
    }
}

/// A record row without the time axis, for a terminal too narrow to place one.
///
/// The selection, the duration, and the outcome stay: they are what a row is
/// read for. The summary takes what is left, then the name gives way, and the
/// kind last.
pub(super) fn compact_record_row(
    ev: &TrajectoryRecord,
    selected: bool,
    width: usize,
    layout: &TurnLayout,
    names: &ModelNames<'_>,
) -> Line<'static> {
    let bc = outcome_color(ev.outcome);
    let duration = record_duration_label(ev);
    let glyphs = detect_glyph_set();
    let cursor = glyphs.timeline_cursor();
    // The tail is what the row is read for, so it is the last thing to give
    // way: the duration goes before the selection, and a row is never wider
    // than the terminal it is drawn in, however narrow.
    let tail = if !duration.is_empty() && width >= 4 + UnicodeWidthStr::width(duration.as_str()) {
        format!(" {duration}")
    } else {
        String::new()
    };
    let prefix = if UnicodeWidthStr::width(tail.as_str()) + 2 <= width {
        if selected { cursor } else { "  " }
    } else {
        ""
    };
    let mut left = width
        .saturating_sub(UnicodeWidthStr::width(prefix) + UnicodeWidthStr::width(tail.as_str()));
    // A non-Ok status word outranks the kind and name: without it the row
    // would carry the outcome in colour alone, which a terminal without
    // colour cannot show. It is kept whole when it fits the row budget.
    let status = status_tag(ev.outcome);
    let status = if UnicodeWidthStr::width(status.as_str()) <= left {
        left -= UnicodeWidthStr::width(status.as_str());
        status
    } else {
        String::new()
    };
    let kind = kind_cell(ev, layout.kind_w);
    let kind = if left > UnicodeWidthStr::width(kind.as_str()) {
        left -= UnicodeWidthStr::width(kind.as_str()) + 1;
        format!("{kind} ")
    } else {
        String::new()
    };
    // A name field carries its own separator, so it takes one column more than
    // the text it holds.
    let name = name_cell(ev, names);
    let name = if left >= 5 {
        let taken = left.min(layout.name_w + 1);
        left -= taken;
        format!("{} ", pad(&truncate_width(&name, taken - 1), taken - 1))
    } else {
        String::new()
    };
    // The store tag is optional information, so it is dropped whole when the
    // room for it is not there; the detail still states the block.
    let cas = cas_tag(ev);
    let cas = if UnicodeWidthStr::width(cas.as_str()) <= left {
        left -= UnicodeWidthStr::width(cas.as_str());
        cas
    } else {
        String::new()
    };
    let summary = format!("{status}{cas}{}", truncate_width(&ev.summary, left));
    line(vec![
        sp(prefix, Color::Cyan),
        sp(kind, Color::DarkGray),
        sp(name, Color::Cyan),
        sp(summary, summary_color(ev.outcome)),
        sp(tail, bc),
    ])
}

/// One Level 1 timeline row: the kind and name of the record, its bar on the
/// turn's time axis, its duration, and its summary with any measured latency
/// appended.
pub(super) fn record_row(
    ev: &TrajectoryRecord,
    selected: bool,
    layout: &TurnLayout,
    names: &ModelNames<'_>,
    axis: &ActiveAxis,
) -> Line<'static> {
    let glyphs = detect_glyph_set();
    let cursor = glyphs.timeline_cursor();
    let prefix = if selected { cursor } else { "  " };
    let duration_label = record_duration_label(ev);
    let bar = positioned_bar(ev.start_ms, ev.duration_ms, axis, layout.bar_area);
    let bc = outcome_color(ev.outcome);
    // An instant is a fact, not a task: it has no span to draw, so its row
    // carries no duration.
    let instantaneous = duration_label.is_empty()
        && !matches!(
            ev.kind,
            TrajectoryRecordKind::Tool | TrajectoryRecordKind::Model | TrajectoryRecordKind::Agent
        );
    let kind = kind_cell(ev, layout.kind_w);
    let name = name_cell(ev, names);
    let mut spans = vec![
        sp(prefix, Color::Cyan),
        sp(pad(&kind, layout.kind_w), Color::DarkGray),
        sp(" ", Color::DarkGray),
        // Padded by display columns, not characters: a wide glyph in the name
        // would otherwise shift the bar and everything after it.
        sp(
            pad(&truncate_width(&name, layout.name_w), layout.name_w),
            Color::Cyan,
        ),
        sp(" ", Color::DarkGray),
        sp(bar, bc),
        sp(" ", Color::DarkGray),
        // Truncated to its column rather than padded: a span wider than the
        // column would push the row past the width it is drawn in.
        sp(
            format!(
                "{:>width$} ",
                if instantaneous {
                    String::new()
                } else {
                    truncate_width(&duration_label, layout.dur_w)
                },
                width = layout.dur_w
            ),
            Color::Gray,
        ),
        sp(" ", Color::DarkGray),
    ];
    spans.extend(row_summary_spans(ev, names, &name, layout.summary_w));
    line(spans)
}

/// The kind column: the kind and, for a call, its place in the turn.
fn kind_cell(ev: &TrajectoryRecord, kind_w: usize) -> String {
    truncate_width(&kind_label_raw(ev), kind_w)
}

/// The name column: the model's short label, or the tool's own name.
fn name_cell(ev: &TrajectoryRecord, names: &ModelNames<'_>) -> String {
    match (ev.kind, ev.name.as_deref()) {
        (TrajectoryRecordKind::Model, Some(id)) => names.short(id),
        (_, Some(name)) => name.to_string(),
        _ => String::new(),
    }
}

/// The measured split of a model call, in the full and compact forms the
/// summary column may use. A part the log did not record stays absent.
fn timing_cells(ev: &TrajectoryRecord) -> (String, String) {
    if ev.kind != TrajectoryRecordKind::Model {
        return (String::new(), String::new());
    }
    let mut parts = Vec::new();
    let mut compact = Vec::new();
    if let Some(t) = ev.timing.as_ref() {
        if let Some(ttft) = t.ttft_ms {
            parts.push(format!("TTFT {}", format_span_ms(ttft)));
            compact.push(format!("TTFT {}", format_span_ms(ttft)));
        }
        if let (Some(decode_ms), Some(out)) =
            (t.decode_ms, ev.usage.as_ref().and_then(|u| u.output))
            && decode_ms > 0
        {
            let rate = format!("{:.1} tok/s", out as f64 / (decode_ms as f64 / 1000.0));
            parts.push(rate.clone());
            compact.push(rate);
        }
        // The split the provider's own blocks measured: how long the call spent
        // thinking and how long it spent producing output. A span the stream
        // never closed stays absent rather than reading as no time.
        if let Some(thinking) = t.reasoning_ms {
            parts.push(format!("thinking {}", format_span_ms(thinking)));
        }
        if let Some(response) = t.response_ms {
            parts.push(format!("generating {}", format_span_ms(response)));
        }
    }
    if let Some(tokens) = token_split(ev) {
        parts.push(tokens);
    }
    (parts.join(" · "), compact.join(" · "))
}

/// The input and output token counts of a model call, when both were reported.
fn token_split(ev: &TrajectoryRecord) -> Option<String> {
    let usage = ev.usage.as_ref()?;
    let input = usage.input?;
    let output = usage.output?;
    Some(format!(
        "{} in / {} out",
        format_tokens(input),
        format_tokens(output)
    ))
}

/// The store tag a row leads with when the tool result kept its output in the
/// block store instead of carrying it whole. It sits ahead of the summary
/// text, so a narrow column drops the prose before it drops which call was
/// externalized.
fn cas_tag(ev: &TrajectoryRecord) -> String {
    match ev.storage.as_ref().and_then(|stored| stored.block.as_ref()) {
        Some(block) => format!("[CAS {}] ", format_byte_size(block.bytes)),
        None => String::new(),
    }
}

/// The status tag a non-Ok row leads its summary with. Ok rows carry no tag,
/// so a successful row stays quiet while a failure, block, refusal, or stop
/// stays readable without colour or a trailing glyph.
fn status_tag(outcome: RecordOutcome) -> String {
    outcome
        .status_label()
        .map(|label| format!("[{label}] "))
        .unwrap_or_default()
}

/// The summary column spans: the status and switch lead and the body summary
/// keep the outcome colour, while the model telemetry prefix reads in muted
/// gray and is separated from the body by two spaces. The combined display
/// width never exceeds summary_w.
fn row_summary_spans(
    ev: &TrajectoryRecord,
    names: &ModelNames<'_>,
    name: &str,
    summary_w: usize,
) -> Vec<Span<'static>> {
    let color = summary_color(ev.outcome);
    let (full, compact) = timing_cells(ev);
    let switch = ev
        .model_switch_from
        .as_ref()
        .map(|prior| format!("[switch: {} -> {}] ", names.short(prior), name))
        .unwrap_or_default();
    let status = status_tag(ev.outcome);
    let status_w = UnicodeWidthStr::width(status.as_str());
    // A tag cut in half reads as noise, so the store tag is included only
    // when it fits beside the status word whole.
    let tag = cas_tag(ev);
    let tag = if status_w + UnicodeWidthStr::width(tag.as_str()) <= summary_w {
        tag
    } else {
        String::new()
    };
    let context = format!("{status}{tag}{switch}").trim_end().to_string();
    let context_w = UnicodeWidthStr::width(context.as_str());
    let context_gap = usize::from(!context.is_empty());
    let available = summary_w.saturating_sub(context_w + context_gap);
    // The suffix gives way in tiers: the full split, then the two figures a
    // reader scans for, then nothing. Clearing it outright hid
    // time-to-first-token on every call that also reported thinking.
    let timing = if !full.is_empty() && UnicodeWidthStr::width(full.as_str()) <= available {
        full
    } else if !compact.is_empty() && UnicodeWidthStr::width(compact.as_str()) <= available {
        compact
    } else {
        String::new()
    };
    if context.is_empty() && timing.is_empty() {
        return vec![sp(truncate_width(&ev.summary, summary_w), color)];
    }
    let timing_w = UnicodeWidthStr::width(timing.as_str());
    let prefix_w = context_w + usize::from(!context.is_empty() && !timing.is_empty()) + timing_w;
    let mut spans = Vec::new();
    if context_w >= summary_w {
        spans.push(sp(truncate_width(&context, summary_w), color));
        return spans;
    }
    if !context.is_empty() {
        let context = if !timing.is_empty() {
            format!("{context} ")
        } else {
            context
        };
        spans.push(sp(context, color));
    }
    if !timing.is_empty() {
        let used = spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum::<usize>();
        let room = summary_w.saturating_sub(used);
        if room > 0 {
            spans.push(sp(truncate_width(&timing, room), Color::DarkGray));
        }
    }
    if prefix_w >= summary_w || ev.summary.is_empty() {
        return spans;
    }
    let separator = if timing.is_empty() { " · " } else { "  " };
    let room = summary_w.saturating_sub(prefix_w + UnicodeWidthStr::width(separator));
    if room < 4 {
        return spans;
    }
    if timing.is_empty() {
        spans.push(sp(separator, color));
    } else {
        spans.push(sp(separator, Color::DarkGray));
    }
    spans.push(sp(truncate_width(&ev.summary, room), color));
    spans
}

/// The bar area and summary width one terminal width gives a turn, for tests
/// that pin the column formula.
#[cfg(test)]
pub(crate) fn layout_widths_for_test(
    records: &[TrajectoryRecord],
    names: &ModelNames<'_>,
    width: usize,
) -> (usize, usize) {
    let plan = ColumnPlan::of(records, names, width);
    (plan.bar_area, plan.summary_w)
}
