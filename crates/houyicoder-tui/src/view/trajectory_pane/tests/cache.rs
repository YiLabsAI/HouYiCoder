//! Cache-break rows, measured duration labels, and the cache filter.

use houyicoder_platform::desktop::glyphs::{GlyphSet, detect_glyph_set};
use ratatui::style::Color;

use super::super::filter::visible_indices;
use super::super::filter::{
    TurnFacts, cycle_filter, filter_status_line, heatmap_levels, overview_line,
};
use super::super::*;
use super::fixtures::{detail_of, lines_text, record_of, turn};
use crate::composition::app;
use std::slice;
use unicode_width::UnicodeWidthStr;

/// A cache row joins the tab cycle only when one exists, its label reads
/// cache, its heatmap column carries the cache colour, and it contributes no
/// latency height.
#[test]
fn test_cache_filter_and_heatmap() {
    let mut tool = record_of(TrajectoryRecordKind::Tool, None);
    tool.duration_ms = 100;
    let mut cache = record_of(TrajectoryRecordKind::Cache, None);
    cache.duration_ms = 1_000;
    cache.duration_measured = false;
    let with_cache = vec![tool.clone(), cache];
    let without = vec![tool.clone(), tool.clone()];

    let facts = TurnFacts::of(&with_cache);
    assert_eq!(facts.cache_rows, 1);
    assert_eq!(
        cycle_filter(&with_cache, RecordFilter::All, 0, true).0,
        RecordFilter::Cache,
        "a turn with a cache row offers the cache filter"
    );
    assert_eq!(
        cycle_filter(&without, RecordFilter::All, 0, true).0,
        RecordFilter::All,
        "a turn without one hides it"
    );
    assert_eq!(visible_indices(&with_cache, RecordFilter::Cache), vec![1]);
    let line = filter_status_line(&with_cache, &facts, RecordFilter::Cache, 0, 1, 120);
    let text = lines_text(&[line]);
    assert!(text.contains("[cache 1]"), "{text}");

    let heat = overview_line(&with_cache, &[], Some(0), 80).expect("heatmap");
    let mut zero = record_of(TrajectoryRecordKind::Context, None);
    zero.duration_ms = 0;
    zero.duration_measured = false;
    let neutral = overview_line(&[tool.clone(), zero], &[], Some(0), 80).expect("heatmap");
    assert_eq!(
        lines_text(slice::from_ref(&heat)),
        lines_text(slice::from_ref(&neutral)),
        "the cache row contributes no latency height"
    );
    let cache_span = heat.spans.last().expect("the cache column");
    let neutral_span = neutral.spans.last().expect("the neutral column");
    assert_eq!(
        cache_span.style.fg,
        Some(Color::Indexed(208)),
        "the cache column carries the cache filter colour"
    );
    assert_ne!(
        cache_span.style.fg, neutral_span.style.fg,
        "the cache colour replaces the neutral bucket colour"
    );
}

/// The portable glyph grade draws the block heatmap characters because its
/// fonts cover them, while the safe grade stays on ASCII.
#[test]
fn test_portable_heatmap_blocks() {
    let portable = heatmap_levels(GlyphSet::Portable);
    assert_eq!(portable, heatmap_levels(GlyphSet::Rich));
    assert!(
        portable.contains(&'█'),
        "portable uses block glyphs: {portable:?}"
    );
    assert!(
        heatmap_levels(GlyphSet::Safe)
            .iter()
            .all(|ch| ch.is_ascii()),
        "the safe grade stays on ASCII"
    );
}

/// A cache row states its cause, measured tokens, and effect at level two,
/// and no outcome tick or zero span at level one.
#[test]
fn test_cache_row_explains_miss() {
    let mut cache = record_of(
        TrajectoryRecordKind::Cache,
        Some("the provider cache expired while the session sat idle"),
    );
    cache.name = Some("ttl expired".into());
    cache.summary = "cache miss · ttl expired · 1100 uncached · 5.0m idle".into();
    cache.input = Some("1200 input · 100 cached (8.3%) · 1100 uncached".into());
    cache.duration_ms = 0;
    cache.duration_measured = false;
    let ask = turn(1, "ask");
    let detail = detail_of(cache);
    let (header, body, _, _) =
        record_detail::draw_event_detail(&ask, &detail, 0, Rect::new(0, 0, 130, 20), 0);
    let head = lines_text(&header);
    assert!(
        !head.contains(detect_glyph_set().gate_open()),
        "a cache row carries no status tick: {head}"
    );
    assert!(!head.contains("0ms"), "no unmeasured span: {head}");
    let body = lines_text(&body);
    assert!(body.contains("cause: ttl expired"), "{body}");
    assert!(body.contains("tokens: 1200 input"), "{body}");
    assert!(
        body.contains("effect: the provider cache expired"),
        "{body}"
    );

    let app = app();
    let area = Rect::new(0, 0, 130, 20);
    let (head, rows, _, _) = detail::draw_turn_detail(&ask, &detail, 0, area, &app);
    let head = lines_text(&head);
    assert!(head.contains("1 cache miss"), "{head}");
    let rows = lines_text(&rows);
    assert!(rows.contains("cache miss · ttl expired"), "{rows}");
    assert!(!rows.contains("0ms"), "the cache row has no span: {rows}");
}

/// The detail header's summary shares the row with its fixed parts at 80, 130,
/// and 200 columns, and only non-fact rows omit the status mark.
#[test]
fn test_detail_header_width_budget() {
    let long: String = "the command output continues with a long detail ".repeat(6);
    let mut prev_room = 0usize;
    for width in [80u16, 130, 200] {
        let mut record = record_of(TrajectoryRecordKind::Tool, Some("out"));
        record.summary = long.clone();
        let detail = detail_of(record);
        let ask = turn(1, "ask");
        let (header, _, _, _) =
            record_detail::draw_event_detail(&ask, &detail, 0, Rect::new(0, 0, width, 20), 0);
        let text = lines_text(&header);
        let first = text.lines().next().unwrap_or("");
        assert!(
            UnicodeWidthStr::width(first) <= width as usize,
            "the header fits width {width}: {first}"
        );
        let room = (0..long.len())
            .take_while(|n| first.contains(&long[..=*n]))
            .last()
            .map(|n| n + 1)
            .unwrap_or(0);
        assert!(
            room > prev_room,
            "width {width} admits more summary: {first}"
        );
        prev_room = room;
        assert!(
            first.contains("10ms  · Record"),
            "a measured span and the record count keep their separator: {first}"
        );
        assert!(
            !first.contains(detect_glyph_set().gate_open()),
            "a clean record carries no status symbol: {first}"
        );
    }
    let mut unmeasured = record_of(TrajectoryRecordKind::Tool, Some("out"));
    unmeasured.duration_ms = 0;
    unmeasured.duration_measured = false;
    let detail = detail_of(unmeasured);
    let ask = turn(1, "ask");
    let (header, _, _, _) =
        record_detail::draw_event_detail(&ask, &detail, 0, Rect::new(0, 0, 130, 20), 0);
    let first = lines_text(&header);
    let first = first.lines().next().unwrap_or("");
    assert!(
        first.contains("preview  · Record"),
        "an unmeasured row keeps its separator too: {first}"
    );
    assert!(
        !first.contains(detect_glyph_set().gate_open()),
        "an unmeasured clean row carries no status symbol: {first}"
    );

    let mut model = record_of(TrajectoryRecordKind::Model, Some("answer"));
    model.name = Some("claude-sonnet-4-5-20250929".into());
    let detail = detail_of(model);
    let (header, _, _, _) =
        record_detail::draw_event_detail(&ask, &detail, 0, Rect::new(0, 0, 80, 20), 0);
    let first = lines_text(&header);
    let first = first.lines().next().unwrap_or("");
    assert!(
        UnicodeWidthStr::width(first) <= 80,
        "a long model id still fits 80 columns: {first}"
    );

    for kind in [TrajectoryRecordKind::Context, TrajectoryRecordKind::Cache] {
        let record = record_of(kind, None);
        let detail = detail_of(record);
        let ask = turn(1, "ask");
        let (header, _, _, _) =
            record_detail::draw_event_detail(&ask, &detail, 0, Rect::new(0, 0, 130, 20), 0);
        let text = lines_text(&header);
        assert!(
            !text.contains(detect_glyph_set().gate_open()),
            "a {kind:?} row carries no status tick: {text}"
        );
    }
}

/// The span labels distinguish an unmeasured span from a measured zero in
/// both the row and its detail.
#[test]
fn test_measured_zero_reads_under() {
    let mut measured = record_of(TrajectoryRecordKind::Tool, None);
    measured.duration_ms = 0;
    measured.duration_measured = true;
    let mut unmeasured = record_of(TrajectoryRecordKind::Tool, None);
    unmeasured.duration_ms = 0;
    unmeasured.duration_measured = false;
    assert_eq!(record_duration_label(&measured), "<1ms");
    assert_eq!(record_duration_label(&unmeasured), "");
    assert_eq!(
        record_duration_label(&record_of(TrajectoryRecordKind::Tool, None)),
        "10ms"
    );

    let app = app();
    let area = Rect::new(0, 0, 130, 20);
    let ask = turn(1, "ask");
    let detail = detail_of(measured);
    let (_, body, _, _) = detail::draw_turn_detail(&ask, &detail, 0, area, &app);
    assert!(
        lines_text(&body).contains("<1ms"),
        "the row shows the measured zero"
    );
    let detail = detail_of(unmeasured);
    let (_, body, _, _) = detail::draw_turn_detail(&ask, &detail, 0, area, &app);
    let rows = lines_text(&body);
    assert!(!rows.contains("<1ms") && !rows.contains("0ms"), "{rows}");
}
