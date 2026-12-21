//! Tests for the level 1 timeline's columns: where the bars are drawn and
//! what the ruler above them says.

use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use houyicoder_protocol::frontend::model::ModelCatalogEntry;

use super::super::axis::{ActiveAxis, positioned_bar, ruler_line_at};
use super::super::detail::layout::layout_widths_for_test;
use super::super::list::draw_turn_list;
use super::super::*;
use super::fixtures::{detail_of, detail_of_all, lines_text, record_of, turn, view};
use crate::composition::app;
use crate::view::relative_time::format_span_ms;
use crate::view::trajectory_pane::filter::{TurnFacts, slow_threshold_ms};
use crate::view::trajectory_pane::state::RecordFilter;
use ratatui::style::Color;
use ratatui::text::Line;
use std::slice::from_ref;
use std::time::{Duration, Instant};

/// Every glyph a timeline bar may draw its columns with.
fn bar_marks() -> Vec<char> {
    let glyphs = detect_glyph_set();
    let mut marks: Vec<char> = (1..8).map(|n| glyphs.timeline_bar_partial(n)).collect();
    marks.push(glyphs.timeline_bar_full());
    marks
}

/// The level 1 timeline as rendered: the ruler line, a row's text, and the
/// display column a bar starts at.
fn timeline_text(record: TrajectoryRecord) -> (String, String) {
    let mut turn = turn(1, "ask");
    turn.duration_ms = 1000;
    let detail = detail_of(record);
    let app = app();
    let marks = bar_marks();
    let (header, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 140, 20), &app);
    let ruler = header
        .iter()
        .map(|l| lines_text(from_ref(l)))
        .find(|l| l.matches('·').count() > 4)
        .expect("a ruler line");
    let row = body
        .iter()
        .map(|l| lines_text(from_ref(l)))
        .find(|l| l.chars().any(|c| marks.contains(&c)))
        .expect("a bar row");
    (ruler, row)
}

/// The bar's first display column in a rendered timeline row.
fn bar_column(row: &str) -> usize {
    let full = detect_glyph_set().timeline_bar_full();
    let marks = bar_marks();
    let start = row
        .char_indices()
        .find(|(_, c)| *c == full)
        .or_else(|| row.char_indices().find(|(_, c)| marks.contains(c)))
        .map(|(index, _)| index)
        .expect("a bar");
    UnicodeWidthStr::width(&row[..start])
}

/// The ruler's axis spans exactly the columns the bars are drawn in: a ruler
/// offset from the bars reads as a measurement that is not there.
#[test]
fn test_timeline_ruler_aligns() {
    let mut record = record_of(TrajectoryRecordKind::Tool, None);
    record.start_ms = 0;
    record.duration_ms = 1000;
    let (ruler, row) = timeline_text(record);
    let zero = ruler.chars().take_while(|c| *c == ' ').count();
    assert_eq!(
        zero,
        bar_column(&row),
        "the ruler's zero sits at the bar's first column: {ruler:?} / {row:?}"
    );
    let glyphs = detect_glyph_set();
    assert_eq!(
        ruler.chars().count(),
        zero + row.matches(glyphs.timeline_bar_full()).count(),
        "and it spans the bar's columns: {ruler:?} / {row:?}"
    );
}

/// The name column counts display columns, so a wide glyph in a record's name
/// does not shift the bar or the columns after it.
#[test]
fn test_timeline_name_aligns() {
    let mut ascii = record_of(TrajectoryRecordKind::Tool, None);
    ascii.name = Some("bash".into());
    let mut wide = record_of(TrajectoryRecordKind::Tool, None);
    wide.name = Some("读文件".into());
    let (_, ascii_row) = timeline_text(ascii);
    let (_, wide_row) = timeline_text(wide);
    assert_eq!(
        bar_column(&ascii_row),
        bar_column(&wide_row),
        "a wide name does not move the bar: {ascii_row:?} / {wide_row:?}"
    );
}

/// A narrow terminal gives up the summary before the duration: every row still
/// fits the width it is drawn in, a clean row carries no outcome symbol, and a
/// measured suffix keeps its own columns where there is room for them.
#[test]
fn test_timeline_fits_narrow() {
    let mut model = record_of(TrajectoryRecordKind::Model, None);
    model.timing = Some(EventTiming {
        total_ms: 620,
        ttft_ms: Some(210),
        decode_ms: Some(410),
        reasoning_ms: None,
        response_ms: None,
    });
    model.usage = Some(EventUsage {
        input: None,
        output: Some(340),
        cache_read: None,
        cache_write: None,
        reasoning: None,
        provenance: UsageProvenance::ALL_REPORTED,
    });
    let cases = [
        (record_of(TrajectoryRecordKind::Tool, None), false),
        (model, true),
    ];
    for (record, measured) in cases {
        for width in [40u16, 60, 80, 100, 140, 160] {
            let mut turn = turn(1, "ask");
            turn.duration_ms = 1000;
            let detail = detail_of(record.clone());
            let app = app();
            let (_, body, _, _) =
                detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, width, 20), &app);
            let row = body.first().expect("a row");
            let text = lines_text(from_ref(row));
            let drawn = UnicodeWidthStr::width(text.as_str());
            assert!(
                drawn <= width as usize,
                "width {width} drew {drawn}: {text:?}"
            );
            let set = detect_glyph_set();
            assert!(
                !text.trim_end().ends_with(set.gate_open())
                    && !text.trim_end().ends_with(set.gate_blocked()),
                "a clean row carries no outcome symbol: {text:?}"
            );
            assert!(
                text.contains("10ms"),
                "the duration keeps its room at {width}: {text:?}"
            );
            // The reply keeps its columns first; a measured suffix fits once
            // the summary has room for both the compact split and the body.
            if measured && width >= 160 {
                assert!(
                    text.contains("tok/s"),
                    "a measured suffix keeps its columns where they fit: {text:?}"
                );
            }
        }
    }
}

/// A medium-width row keeps a short wait beside the reply when the full
/// telemetry cannot share the summary column.
#[test]
fn test_timeline_keeps_minimal_ttft() {
    let mut record = record_of(TrajectoryRecordKind::Model, None);
    record.name = Some("deepseek-v4-pro-0813".into());
    record.ordinal = 1;
    record.summary = "first reply".into();
    record.duration_ms = 900;
    record.timing = Some(EventTiming {
        total_ms: 900,
        ttft_ms: Some(210),
        decode_ms: Some(600),
        reasoning_ms: None,
        response_ms: None,
    });
    record.usage = Some(EventUsage {
        output: Some(600),
        ..EventUsage::default()
    });
    let mut turn = turn(1, "ask");
    turn.duration_ms = 1_000;
    let detail = detail_of(record);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 130, 20), &app);
    let text = lines_text(from_ref(&body[0]));
    assert!(
        text.contains("TTFT 210ms"),
        "the wait stays at 130 columns: {text:?}"
    );
    assert!(
        text.contains("first reply"),
        "the reply stays beside it: {text:?}"
    );
    assert!(
        !text.contains("tok/s"),
        "only the wait fits the budget: {text:?}"
    );
}

/// A terminal too narrow for a time axis gets the row without one: the kind,
/// the name, the duration, and the summary are what a row is read for, and none
/// of them may be cut off the end.
#[test]
fn test_timeline_compact_narrow() {
    let mut record = record_of(TrajectoryRecordKind::Tool, Some("bash"));
    record.summary = "cargo test --workspace".into();
    record.duration_ms = 3_200;

    for width in [1usize, 2, 5, 8, 10, 19, 20, 30, 39] {
        let detail = detail_of(record.clone());
        let app = app();
        let (header, body, _, _) = detail::draw_turn_detail(
            &turn(1, "ask"),
            &detail,
            0,
            Rect::new(0, 0, width as u16, 20),
            &app,
        );
        let row = lines_text(&body);
        assert!(
            !lines_text(&header).contains("···"),
            "no ruler without a bar at {width} columns: {:?}",
            lines_text(&header)
        );
        if width >= 4 + 4 + 2 {
            assert!(
                row.contains("3.2s"),
                "the duration stays where there is room for it, {width} columns: {row}"
            );
        }
        let set = detect_glyph_set();
        assert!(
            !row.trim_end().ends_with(set.gate_open())
                && !row.trim_end().ends_with(set.gate_blocked()),
            "a clean row carries no outcome symbol: {row}"
        );
        for line in body.iter() {
            assert!(
                line.width() <= width,
                "the row fits the terminal at {width} columns: {row}"
            );
        }
        if width >= 20 {
            assert!(
                row.contains("tool"),
                "a row with room names what it was, {width} columns: {row}"
            );
        }
    }

    // At the width a bar is drawn in, the axis is back. Below it the row drops
    // the axis rather than drawing one the terminal would cut.
    let detail = detail_of(record);
    let app = app();
    let (header, body, _, _) =
        detail::draw_turn_detail(&turn(1, "ask"), &detail, 0, Rect::new(0, 0, 60, 20), &app);
    assert!(
        lines_text(&header).contains("0s") && lines_text(&header).contains("3.2s"),
        "a ruler at 60 columns: {:?}",
        lines_text(&header)
    );
    assert!(
        lines_text(&body).contains("bash"),
        "the name column is back with the axis: {:?}",
        lines_text(&body)
    );
}

/// A compact row keeps the selection cursor and the explicit status word when
/// its summary is cut, and a wide glyph in a name does not push the duration
/// off the row.
#[test]
fn test_compact_row_keeps_status() {
    let mut record = record_of(TrajectoryRecordKind::Tool, Some("测试工具"));
    record.summary = "运行测试".into();
    record.outcome = RecordOutcome::Failed;
    record.duration_ms = 1_000;

    // Two records, so the cursor can be on the second one rather than clamping
    // onto the only row.
    let mut second = record.clone();
    second.summary = "另一件事".into();
    for cursor in [0usize, 1] {
        let detail = detail_of_all(vec![record.clone(), second.clone()]);
        let app = app();
        let (_, body, _, _) = detail::draw_turn_detail(
            &turn(1, "ask"),
            &detail,
            cursor,
            Rect::new(0, 0, 30, 20),
            &app,
        );
        let rows: Vec<String> = body.iter().map(|l| lines_text(from_ref(l))).collect();
        let cursor = detect_glyph_set().timeline_cursor();
        let marked: Vec<&String> = rows.iter().filter(|row| row.starts_with(cursor)).collect();
        assert_eq!(marked.len(), 1, "one row carries the cursor: {rows:?}");
        assert!(
            marked[0].contains("[failed]"),
            "and it is the row the cursor is on: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| {
                row.contains("[failed]")
                    && row.contains("1.0s")
                    && !row.trim_end().ends_with(detect_glyph_set().gate_blocked())
            }),
            "every row keeps its status word and duration: {rows:?}"
        );
        for line in body.iter() {
            assert!(line.width() <= 30, "the row fits: {rows:?}");
        }
    }
}

/// A compact row keeps the non-Ok status word whenever the row budget can hold
/// it, even with a long tool name that used to squeeze the tag out.
#[test]
fn test_compact_status_survives_narrow() {
    let outcomes = [
        (RecordOutcome::Failed, "[failed]"),
        (RecordOutcome::Blocked, "[blocked]"),
        (RecordOutcome::Refused, "[refused]"),
        (RecordOutcome::Stopped, "[stopped]"),
        (RecordOutcome::Pending, "[pending]"),
        (RecordOutcome::Unknown, "[unknown]"),
    ];
    for (outcome, tag) in outcomes {
        let mut record = record_of(TrajectoryRecordKind::Tool, Some("memory_read"));
        record.summary = "command output".into();
        record.outcome = outcome;
        record.duration_ms = 3_200;
        let detail = detail_of_all(vec![record]);
        for width in 19usize..=31 {
            let app = app();
            let (_, body, _, _) = detail::draw_turn_detail(
                &turn(1, "ask"),
                &detail,
                0,
                Rect::new(0, 0, width as u16, 20),
                &app,
            );
            let row = lines_text(&body);
            let need = 2 + UnicodeWidthStr::width(format!("{tag} ").as_str()) + 5;
            if width >= need {
                assert!(row.contains(tag), "width {width}: {tag} survives: {row}");
            }
            assert!(
                body.iter().all(|line| line.width() <= width),
                "width {width} fits: {row}"
            );
        }
    }
}

/// The axis stops growing at its cap: a wide terminal spends the extra columns
/// on the name and summary, so a model row keeps its wait and rate instead of
/// losing them to a bar the eye cannot read.
#[test]
fn test_timeline_bar_is_capped() {
    let mut record = record_of(TrajectoryRecordKind::Model, None);
    record.start_ms = 0;
    record.duration_ms = 1000;
    record.timing = Some(EventTiming {
        total_ms: 1000,
        ttft_ms: Some(210),
        decode_ms: Some(600),
        reasoning_ms: Some(300),
        response_ms: Some(400),
    });
    record.usage = Some(EventUsage {
        output: Some(600),
        ..EventUsage::default()
    });
    let mut turn = turn(1, "ask");
    turn.duration_ms = 1000;
    let detail = detail_of(record);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 300, 20), &app);
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(
        text.matches(detect_glyph_set().timeline_bar_full()).count(),
        TIMELINE_BAR_MAX_W,
        "the bar stops at its cap: {text:?}"
    );
    assert!(text.contains("TTFT 210ms"), "the wait survives: {text}");
}

/// At a common 130-column terminal a turn that used two models still shows the
/// model column; hiding it below 148 columns hid the switch itself.
#[test]
fn test_model_column_survives_narrow() {
    let turn = TrajectoryTurn {
        models: vec![
            "deepseek-v4-pro-0813".to_string(),
            "deepseek-v4.1-flash".to_string(),
        ],
        tokens_in: Some(1_200),
        tokens_out: Some(500),
        duration_ms: 100,
        ..turn(1, "switched")
    };
    let view = TrajectoryView {
        models_used: 2,
        ..view(vec![TrajectoryRow::Turn(turn)])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 130, 10),
    );
    let text: String = body[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        text.contains("deepseek-v4-pr") && text.contains("+1"),
        "the switch stays visible at 130 columns: {text:?}"
    );
}

/// The switch marker leads the row and survives a reply: it is a field on the
/// record, rendered where the row is drawn, not text folded into the summary.
#[test]
fn test_row_states_switch_marker() {
    let mut record = record_of(TrajectoryRecordKind::Model, None);
    record.name = Some("deepseek-v4.1-flash".into());
    record.ordinal = 2;
    record.model_switch_from = Some("deepseek-v4-pro-0813".into());
    let mut turn = turn(1, "ask");
    turn.duration_ms = 1000;
    turn.models = vec![
        "deepseek-v4-pro-0813".to_string(),
        "deepseek-v4.1-flash".to_string(),
    ];
    let detail = detail_of(record);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 200, 20), &app);
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("[switch: deepseek-v4-pro-0813 -> deepseek-v4.1-flash]"),
        "the row leads with the switch: {text:?}"
    );
}

/// The axis describes the work, not the wait: a long idle gap collapses, the
/// steps keep distinct widths, and an instant is a dot rather than a rule that
/// stacks into a column.
#[test]
fn test_waterfall_active_scale() {
    let mut context = record_of(TrajectoryRecordKind::Context, None);
    context.start_ms = 0;
    context.duration_ms = 0;
    let mut fast = record_of(TrajectoryRecordKind::Tool, None);
    fast.name = Some("glob".into());
    fast.start_ms = 100;
    fast.duration_ms = 50;
    let mut model = record_of(TrajectoryRecordKind::Model, None);
    model.name = Some("deepseek-v4-pro-0813".into());
    model.ordinal = 1;
    model.start_ms = 200;
    model.duration_ms = 3_000;
    let mut slow = record_of(TrajectoryRecordKind::Tool, None);
    slow.name = Some("bash".into());
    slow.start_ms = 10_000;
    slow.duration_ms = 60_000;
    // A permission prompt held the turn for half an hour.
    let mut after_wait = record_of(TrajectoryRecordKind::Model, None);
    after_wait.name = Some("deepseek-v4-pro-0813".into());
    after_wait.ordinal = 2;
    after_wait.start_ms = 1_800_000;
    after_wait.duration_ms = 3_000;
    let mut turn = turn(1, "ask");
    turn.models = vec!["deepseek-v4-pro-0813".to_string()];
    turn.model_chain = vec!["deepseek-v4-pro-0813".to_string()];
    turn.duration_ms = 1_803_000;
    let detail = detail_of_all(vec![context, fast, model, slow, after_wait]);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 120, 20), &app);
    let rows: Vec<String> = body
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    let all = rows.join("\n");
    assert!(!all.contains('┃'), "an instant draws no rule: {all}");
    // The bar is drawn in eighths of a column, so compare the drawn length in
    // eighths rather than in characters: a three-second call is one character
    // wide but seven eighths, and a fifty-millisecond call is one eighth.
    let glyphs = detect_glyph_set();
    let eighths = |row: &str| -> usize {
        row.chars()
            .map(|c| {
                if c == glyphs.timeline_bar_full() {
                    8
                } else {
                    (1..8)
                        .rev()
                        .find(|n| glyphs.timeline_bar_partial(*n) == c)
                        .unwrap_or(0)
                }
            })
            .sum()
    };
    let widths: Vec<usize> = rows.iter().map(|r| eighths(r)).collect();
    assert!(
        widths[1] < widths[2] && widths[2] < widths[3],
        "50ms, 3s and 60s must differ in width: {widths:?}\n{all}"
    );
    assert!(
        rows[0].contains(glyphs.timeline_instant()),
        "the instant is a dot: {:?}",
        rows[0]
    );
    assert!(
        !rows[0].contains("0ms"),
        "an instant states no duration: {:?}",
        rows[0]
    );
    assert!(
        rows.iter().any(|r| r.contains("model 1")),
        "the call ordinal is stated: {all}"
    );
}

/// A zero thinking count stays off the turn header, while a measured thinking
/// span still states its duration without an empty token bracket.
#[test]
fn test_header_hides_zero_thinking() {
    let mut timed = turn(1, "ask");
    timed.reasoning_ms = Some(102_000);
    timed.reasoning_tokens = Some(0);
    let detail = detail_of_all(Vec::new());
    let app = app();
    let (header, _, _, _) =
        detail::draw_turn_detail(&timed, &detail, 0, Rect::new(0, 0, 140, 20), &app);
    let text = lines_text(&header);
    assert!(text.contains("thinking 1m 42s"), "the span stays: {text:?}");
    assert!(
        !text.contains("(0)") && !text.contains("0 tok"),
        "a zero token count is omitted: {text:?}"
    );

    let mut silent = turn(1, "ask");
    silent.reasoning_ms = Some(0);
    silent.reasoning_tokens = Some(0);
    let (header, _, _, _) =
        detail::draw_turn_detail(&silent, &detail, 0, Rect::new(0, 0, 140, 20), &app);
    let text = lines_text(&header);
    assert!(
        !text.contains("thinking"),
        "zero counts leave the header quiet: {text:?}"
    );
}

/// The turn header carries what the list row no longer spends columns on: the
/// thinking span and tokens, the effort, and the chain of models the turn ran
/// through.
#[test]
fn test_header_states_chain() {
    let mut turn = turn(1, "ask");
    turn.reasoning_ms = Some(63_000);
    turn.reasoning_tokens = Some(4_200);
    turn.efforts = vec!["high".into()];
    turn.model_chain = vec![
        "deepseek-v4-pro-0813".to_string(),
        "deepseek-v4.1-flash".to_string(),
    ];
    let detail = detail_of_all(Vec::new());
    let app = app();
    let (header, _, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 140, 20), &app);
    let text = lines_text(&header);
    assert!(text.contains("thinking 1m 3s (4.2k)"), "thinking: {text:?}");
    assert!(text.contains("effort high"), "effort: {text:?}");
    assert!(
        text.contains("models: deepseek-v4-pro-0813 → deepseek-v4.1-flash"),
        "the chain: {text:?}"
    );
}

/// The overview line, found by the column that marks the selected row.
fn find_overview<'a>(header: &'a [Line<'static>]) -> Option<&'a Line<'static>> {
    header
        .iter()
        .find(|l| l.spans.iter().any(|s| s.style.bg == Some(Color::Cyan)))
}

#[test]
fn test_short_turn_hides_overview() {
    let records = vec![
        record_of(TrajectoryRecordKind::Context, None),
        record_of(TrajectoryRecordKind::Tool, None),
    ];
    let turn = turn(1, "short");
    let detail = detail_of_all(records);
    let app = app();
    let (header, _, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 120, 20), &app);
    let text = lines_text(&header);
    assert!(
        find_overview(&header).is_none(),
        "short turn omits the overview"
    );
    assert!(!text.contains("[all "), "short turn omits filter: {text:?}");
}

#[test]
fn test_long_turn_renders_overview() {
    let mut records = Vec::new();
    for i in 0..80 {
        let mut r = record_of(TrajectoryRecordKind::Tool, None);
        r.ordinal = (i + 1) as u32;
        r.start_ms = (i as u64) * 50;
        r.duration_ms = 25;
        if i == 17 || i == 70 {
            r.outcome = RecordOutcome::Failed;
            r.failures = 1;
        }
        records.push(r);
    }
    let mut turn = turn(1, "long");
    turn.duration_ms = 4000;
    let detail = detail_of_all(records);
    let app = app();
    let (header, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 60, Rect::new(0, 0, 120, 20), &app);
    let text = lines_text(&header);
    assert!(text.contains("[all 80]"), "filter line present: {text:?}");
    assert!(text.contains("fails 2"), "fail count shown: {text:?}");
    assert!(
        text.contains("61 / 80"),
        "selected row position shown: {text:?}"
    );
    let heat = find_overview(&header).expect("overview rendered");
    assert!(
        heat.spans.iter().any(|s| s.style.fg == Some(Color::Red)),
        "sparse failure survives bucket aggregation as red"
    );
    assert_eq!(body.len(), 20 - header.len() - 2);
    let selected: Vec<_> = body
        .iter()
        .filter(|l| {
            l.spans
                .iter()
                .all(|s| s.style.bg == Some(Color::Indexed(238)))
        })
        .collect();
    assert_eq!(
        selected.len(),
        1,
        "exactly the selected row carries the selection background"
    );
    assert!(lines_text(from_ref(selected[0])).contains("tool 61"));

    app.ui
        .panes
        .trajectory
        .set_record_filter(RecordFilter::Failed);
    let (f_head, f_body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 120, 20), &app);
    let f_text = lines_text(&f_head);
    assert!(
        f_text.contains("[fails 2]"),
        "active filter bracketed: {f_text:?}"
    );
    assert!(
        f_text.contains("1 / 2"),
        "position within the filter: {f_text:?}"
    );
    let f_heat = find_overview(&f_head).expect("overview under a filter");
    assert!(
        f_heat
            .spans
            .iter()
            .all(|s| s.style.bg != Some(Color::Indexed(236))),
        "scattered filtered rows mark only the selection on the overview"
    );
    assert_eq!(
        f_body.len(),
        2,
        "the failed filter keeps only failing records"
    );
}

#[test]
fn test_four_digit_ordinal_aligns() {
    let mut m1 = record_of(TrajectoryRecordKind::Model, None);
    m1.name = Some("deepseek-v4.1-flash".into());
    m1.ordinal = 1;
    m1.start_ms = 0;
    m1.duration_ms = 100_000;
    let mut m2 = record_of(TrajectoryRecordKind::Model, None);
    m2.name = Some("deepseek-v4.1-flash".into());
    m2.ordinal = 1398;
    m2.start_ms = 0;
    m2.duration_ms = 1_152_000;
    let mut turn = turn(1, "wide ordinal");
    turn.duration_ms = 1_200_000;
    let detail = detail_of_all(vec![m1, m2]);
    let app = app();
    let (header, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 140, 20), &app);
    let ruler = header
        .iter()
        .map(|l| lines_text(from_ref(l)))
        .find(|l| l.matches('·').count() > 4)
        .expect("ruler");
    let rows: Vec<String> = body.iter().map(|l| lines_text(from_ref(l))).collect();
    assert!(
        rows[1].contains("model 1398"),
        "full ordinal fits: {:?}",
        rows[1]
    );
    assert!(
        rows[1].contains("19m 12s"),
        "long duration fits: {:?}",
        rows[1]
    );
    assert_eq!(
        bar_column(&rows[0]),
        bar_column(&rows[1]),
        "four-digit ordinal keeps bar columns aligned"
    );
    let zero = ruler.chars().take_while(|c| *c == ' ').count();
    assert_eq!(
        zero,
        bar_column(&rows[0]),
        "ruler aligns with dynamic kind width"
    );
}

#[test]
fn test_narrow_hides_overview() {
    let records = (0..30)
        .map(|i| {
            let mut r = record_of(TrajectoryRecordKind::Tool, None);
            r.ordinal = i + 1;
            r
        })
        .collect();
    let turn = turn(1, "narrow");
    let detail = detail_of_all(records);
    let app = app();
    let (header, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 39, 15), &app);
    assert!(
        find_overview(&header).is_none(),
        "overview hides below 40 cols"
    );
    for row in &body {
        let s = lines_text(from_ref(row));
        assert!(
            UnicodeWidthStr::width(s.as_str()) <= 39,
            "fits width: {s:?}"
        );
    }
}

/// The overview marks the selected row's column inverted and the on-screen
/// columns with a shared background, keeps a compaction visible beside a
/// failure, and keeps a single failure red.
#[test]
fn test_overview_marks_selection() {
    let mut records = vec![record_of(TrajectoryRecordKind::Tool, None); 50];
    records[1].outcome = RecordOutcome::Failed;
    records[1].failures = 1;
    records[40].duration_ms = 90_000;
    records[0].kind = TrajectoryRecordKind::Compaction;
    records[20].outcome = RecordOutcome::Failed;
    records[20].failures = 1;
    let on_screen: Vec<usize> = (25..35).collect();
    let heat = filter::overview_line(&records, &on_screen, Some(30), 40).expect("overview");
    let cells = &heat.spans[1..];
    assert_eq!(cells.len(), 36, "one column per bucket across the width");
    let selected: Vec<usize> = (0..cells.len())
        .filter(|&i| cells[i].style.bg == Some(Color::Cyan))
        .collect();
    assert_eq!(selected.len(), 1, "exactly one selected column");
    assert!(
        cells
            .iter()
            .any(|c| c.style.bg == Some(Color::Indexed(236))),
        "the on-screen columns share a background"
    );
    assert_eq!(
        cells[0].style.fg,
        Some(Color::Magenta),
        "a compaction outranks the failure beside it"
    );
    assert_eq!(
        cells[20 * 36 / 50].style.fg,
        Some(Color::Red),
        "a failure is red"
    );
    let peak = cells[40 * 36 / 50].content.clone();
    let base = cells[10].content.clone();
    assert_ne!(peak, base, "the 90s call stands out as a peak");
}

#[test]
fn test_status_fails_match_row() {
    let mut agent = record_of(TrajectoryRecordKind::Agent, Some("general-purpose"));
    agent.failures = 20;
    agent.outcome = RecordOutcome::Failed;
    let mut tool = record_of(TrajectoryRecordKind::Tool, Some("bash"));
    tool.failures = 1;
    tool.outcome = RecordOutcome::Failed;
    let mut blocked = record_of(TrajectoryRecordKind::Tool, Some("bash"));
    blocked.outcome = RecordOutcome::Blocked;
    let mut records = vec![record_of(TrajectoryRecordKind::Model, None); 20];
    records.extend([agent, tool, blocked]);
    let facts = TurnFacts::of(&records);
    assert_eq!(
        facts.failures, 21,
        "the fails figure sums the rows' failures"
    );
    assert_eq!(facts.failed_rows, 2);
    assert_eq!(facts.blocked_rows, 1);
    let bar = filter::filter_status_line(&records, &facts, RecordFilter::All, 0, 23, 120);
    let text = lines_text(from_ref(&bar));
    assert!(text.contains("fails 21"), "{text:?}");
    assert!(text.contains("blocked 1"), "{text:?}");
    assert!(
        !text.contains("slow"),
        "instant rows are not slow: {text:?}"
    );
}

#[test]
fn test_narrow_filter_shows_range() {
    let mut records = vec![record_of(TrajectoryRecordKind::Tool, None); 2_925];
    records[17].outcome = RecordOutcome::Failed;
    records[17].failures = 1;
    records[18].duration_ms = 45_000;
    let facts = TurnFacts::of(&records);
    let bar = filter::filter_status_line(&records, &facts, RecordFilter::All, 1_419, 2_925, 34);
    let rendered = lines_text(from_ref(&bar));
    assert!(
        UnicodeWidthStr::width(rendered.as_str()) <= 34,
        "position must fit: {rendered:?}"
    );
    assert!(rendered.contains("1,420 / 2,925"), "{rendered:?}");
}

#[test]
fn test_empty_filter_reports_zero() {
    let records = vec![record_of(TrajectoryRecordKind::Tool, None); 12];
    let facts = TurnFacts::of(&records);
    let bar = filter::filter_status_line(&records, &facts, RecordFilter::All, 5, 0, 6);
    let rendered = lines_text(from_ref(&bar));
    assert_eq!(rendered, "0 / 0");
}

/// A compaction row has its own filter: the label counts it in magenta, the
/// filter keeps only compaction rows, and Tab reaches it from All.
#[test]
fn test_compacted_rows_match_label() {
    let mut records = vec![record_of(TrajectoryRecordKind::Tool, Some("bash")); 4];
    records[2].kind = TrajectoryRecordKind::Compaction;
    records[2].name = None;
    records[2].summary = "300k → 9k (-97.0%) · first pass".into();
    let facts = TurnFacts::of(&records);
    assert_eq!(facts.compacted_rows, 1);
    assert_eq!(
        filter::visible_indices(&records, RecordFilter::Compacted),
        vec![2]
    );
    let (first, cursor) = filter::cycle_filter(&records, RecordFilter::All, 0, true);
    assert_eq!((first, cursor), (RecordFilter::Compacted, 0));

    let bar = filter::filter_status_line(&records, &facts, RecordFilter::All, 0, 4, 160);
    let label = bar
        .spans
        .iter()
        .find(|s| s.content.contains("compact 1"))
        .expect("the compaction label");
    assert_eq!(label.style.fg, Some(Color::Magenta));

    let mut turn = turn(1, "compact");
    turn.duration_ms = 1_000;
    let detail = detail_of_all(records);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 2, Rect::new(0, 0, 120, 40), &app);
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("(-97.0%)"),
        "the row states the share: {text:?}"
    );
}

/// A hook-blocked row reads like the label that counts it: the blocked label
/// and the row's summary share yellow, the filter keeps exactly those rows,
/// a declined call is yellow too but not counted, and a call cut off by the
/// turn's end stays plain.
#[test]
fn test_blocked_rows_match_label() {
    let mut records = vec![record_of(TrajectoryRecordKind::Tool, Some("bash")); 60];
    for (i, r) in records.iter_mut().enumerate() {
        r.summary = format!("row {i}");
    }
    records[5].outcome = RecordOutcome::Blocked;
    records[30].outcome = RecordOutcome::Blocked;
    records[10].outcome = RecordOutcome::Refused;
    records[12].outcome = RecordOutcome::Stopped;
    records[20].outcome = RecordOutcome::Failed;
    records[20].failures = 1;
    let facts = TurnFacts::of(&records);
    assert_eq!(facts.blocked_rows, 2);
    let (first, _) = filter::cycle_filter(&records, RecordFilter::All, 0, true);
    let (second, cursor) = filter::cycle_filter(&records, first, 0, true);
    assert_eq!(
        (first, second),
        (RecordFilter::Failed, RecordFilter::Blocked)
    );
    assert_eq!(filter::visible_indices(&records, second), vec![5, 30]);
    assert_eq!(
        cursor, 1,
        "anchored on the first blocked row after the failure"
    );

    let mut turn = turn(1, "blocked");
    turn.duration_ms = 1_000;
    let detail = detail_of_all(records);
    let app = app();
    let (header, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 12, Rect::new(0, 0, 120, 40), &app);
    let label = header
        .iter()
        .flat_map(|l| l.spans.iter())
        .find(|s| s.content.contains("blocked 2"))
        .expect("the blocked label");
    assert_eq!(label.style.fg, Some(Color::Yellow));
    let row_span = |row: &str| {
        body.iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content.trim().ends_with(row))
            .map(|s| s.style.fg)
    };
    assert_eq!(
        row_span("row 5"),
        Some(Some(Color::Yellow)),
        "blocked reads yellow"
    );
    assert_eq!(
        row_span("row 10"),
        Some(Some(Color::Yellow)),
        "declined reads yellow"
    );
    assert_eq!(
        row_span("row 20"),
        Some(Some(Color::Red)),
        "failed reads red"
    );
    assert_eq!(
        row_span("row 12"),
        Some(Some(Color::White)),
        "cut off stays plain"
    );
    let text = lines_text(&body);
    for label in [
        "[blocked] · row 5",
        "[refused] · row 10",
        "[stopped] · row 12",
        "[failed] · row 20",
    ] {
        assert!(
            text.contains(label),
            "the row states {label} without relying on colour: {text}"
        );
    }

    let narrow =
        filter::filter_status_line(&detail.records, &facts, RecordFilter::Blocked, 0, 2, 20);
    assert!(lines_text(from_ref(&narrow)).starts_with("[blocked]"));
}

/// At every common terminal width the bar keeps the larger share of the row
/// through 200 columns, every row fits its width, the failed row states its
/// status word while a clean row carries no symbol, and a 104s call draws far
/// longer than a 1.1s call on the same 778s axis.
#[test]
fn test_timeline_wide_columns() {
    let mut long = record_of(TrajectoryRecordKind::Model, None);
    long.name = Some("deepseek-v4-pro-0813".into());
    long.model_switch_from = Some("provider/deepseek-v4.1-flash".into());
    long.summary = "a long model call summary that needs space".into();
    long.ordinal = 1;
    long.start_ms = 0;
    long.duration_ms = 104_000;
    long.outcome = RecordOutcome::Failed;
    long.failures = 1;
    let mut short = record_of(TrajectoryRecordKind::Tool, Some("bash"));
    short.summary = "quick check".into();
    short.start_ms = 104_000;
    short.duration_ms = 1_100;
    let records = vec![long, short];
    let mut turn = turn(1, "long turn");
    turn.duration_ms = 778_000;
    let detail = detail_of_all(records.clone());
    let app = app();
    let glyphs = detect_glyph_set();
    let partials: Vec<char> = (1..8).map(|e| glyphs.timeline_bar_partial(e)).collect();
    let bar_cells = |text: &str| {
        text.chars()
            .filter(|c| *c == glyphs.timeline_bar_full() || partials.contains(c))
            .count()
    };

    for width in [80u16, 100, 120, 130, 160, 200, 300] {
        let (bar_area, summary_w) = layout_widths_for_test(&records, width as usize);
        if bar_area < TIMELINE_BAR_MAX_W {
            assert!(
                bar_area.abs_diff(summary_w) <= 1,
                "width {width}: bar {bar_area} and summary {summary_w} share the room evenly"
            );
        } else {
            assert!(
                summary_w >= bar_area,
                "width {width}: the capped bar gives the leftover to the summary"
            );
        }
        let (_, body, _, _) =
            detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, width, 30), &app);
        assert_eq!(body.len(), 2, "width {width}: both records render");
        let row_texts: Vec<String> = body.iter().map(|l| lines_text(from_ref(l))).collect();
        for (row, failed) in [(&row_texts[0], true), (&row_texts[1], false)] {
            let drawn = UnicodeWidthStr::width(row.as_str());
            assert!(
                drawn <= width as usize,
                "width {width} drew {drawn}: {row:?}"
            );
            let tail = row.trim_end();
            if failed {
                assert!(
                    row.contains("[failed]"),
                    "width {width}: the failed status word survives: {row:?}"
                );
                assert!(
                    !tail.ends_with(glyphs.gate_blocked()),
                    "width {width}: the failed row drops the trailing symbol: {row:?}"
                );
            } else {
                assert!(
                    !tail.ends_with(glyphs.gate_open()) && !tail.ends_with(glyphs.gate_blocked()),
                    "width {width}: a clean row carries no trailing symbol: {row:?}"
                );
            }
        }
        let long_cells = bar_cells(&row_texts[0]);
        let short_cells = bar_cells(&row_texts[1]);
        assert!(
            long_cells >= short_cells * 4,
            "width {width}: 104s bar {long_cells} cells outdraws 1.1s bar {short_cells}: {:?}",
            row_texts
        );
    }
}

/// A catalog label never replaces the real model id, and every model row keeps
/// the vendor and version whole.
#[test]
fn test_model_keeps_real_name() {
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.entries = vec![ModelCatalogEntry {
        id: "deepseek-v4.1-flash-1214".into(),
        display_name: Some("Flash 1214".into()),
        description: None,
        effort: None,
        capabilities: Default::default(),
    }];
    let mut prior = record_of(TrajectoryRecordKind::Model, None);
    prior.name = Some("provider/deepseek-v4-pro-0813".into());
    prior.ordinal = 1;
    prior.duration_ms = 100;
    let mut now = record_of(TrajectoryRecordKind::Model, None);
    now.name = Some("deepseek-v4.1-flash-1214".into());
    now.model_switch_from = Some("provider/deepseek-v4-pro-0813".into());
    now.ordinal = 2;
    now.summary = "next".into();
    let detail = detail_of_all(vec![prior, now]);
    let mut turn = turn(1, "switched");
    turn.duration_ms = 1000;
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 200, 20), &app);
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("[switch: deepseek-v4-pro-0813 -> deepseek-v4.1-flash-1214]"),
        "the switch names the real ids: {text:?}"
    );
    assert!(
        text.contains("deepseek-v4-pro-0813") && text.contains("deepseek-v4.1-flash-1214"),
        "every model row keeps its real id: {text:?}"
    );
    assert!(
        !text.contains("Flash 1214"),
        "the catalog label does not replace the id: {text:?}"
    );
    let (_, narrow_body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 60, 20), &app);
    let narrow: String = narrow_body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        narrow.contains("deepseek-v4.1"),
        "the compact row keeps the current real id: {narrow:?}"
    );
    assert!(
        !narrow.contains("Flash 1214"),
        "the compact row does not use the catalog label: {narrow:?}"
    );
}

/// A gateway route is dropped while the real model id stays whole through the
/// vendor and version, even when the catalog carries no label.
#[test]
fn test_model_drops_gateway() {
    let mut app = app();
    app.sessions.current.capabilities.model.catalog.entries = vec![ModelCatalogEntry {
        id: "provider/deepseek-v4.1-flash-1214".into(),
        display_name: None,
        description: None,
        effort: None,
        capabilities: Default::default(),
    }];
    let mut record = record_of(TrajectoryRecordKind::Model, None);
    record.name = Some("provider/deepseek-v4.1-flash-1214".into());
    record.duration_ms = 100;
    let detail = detail_of(record);
    let mut gateway_turn = turn(1, "gateway");
    gateway_turn.duration_ms = 100;
    let (_, body, _, _) =
        detail::draw_turn_detail(&gateway_turn, &detail, 0, Rect::new(0, 0, 140, 20), &app);
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("deepseek-v4.1-flash-1214"),
        "the real id survives whole: {text:?}"
    );
    assert!(
        !text.contains("provider/"),
        "the gateway route is not shown: {text:?}"
    );
    let ask = turn(1, "ask");
    let (l2_header, _, _, _) =
        record_detail::draw_event_detail(&ask, &detail, 0, Rect::new(0, 0, 140, 20), 0);
    let l2 = lines_text(&l2_header);
    assert!(
        l2.contains("deepseek-v4.1-flash-1214") && !l2.contains("provider/"),
        "the detail level names the same real id: {l2:?}"
    );
}

/// The name column gains its wide allowance at 120 columns, the bar sits one
/// space past the name column, and the wide bar stops at its cap.
#[test]
fn test_timeline_columns_balance() {
    let long_name = "abcdefghijklmnopqrstuvwxyz";
    let mut record = record_of(TrajectoryRecordKind::Tool, Some(long_name));
    record.name = Some(long_name.into());
    record.summary = "run".into();
    record.duration_ms = 1_000;
    let mut turn = turn(1, "columns");
    turn.duration_ms = 1_000;
    let app = app();
    let row_at = |width: u16| {
        let detail = detail_of(record.clone());
        let (_, body, _, _) =
            detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, width, 20), &app);
        lines_text(from_ref(&body[0]))
    };
    let compact_row = row_at(100);
    let wide = row_at(120);
    assert_eq!(
        bar_column(&compact_row),
        27,
        "a 100-column terminal gives the name 16 columns plus the bar gap: {compact_row:?}"
    );
    assert_eq!(
        bar_column(&wide),
        35,
        "a 120-column terminal gives the name 24 columns plus the bar gap: {wide:?}"
    );
    assert!(
        wide.contains("abcdefghijklmnopqrs") && !compact_row.contains("abcdefghijklmnopqrs"),
        "the wide name column keeps more of the name: {compact_row:?} / {wide:?}"
    );
    let records = vec![record];
    let (bar, summary) = layout_widths_for_test(&records, 300);
    assert_eq!(bar, TIMELINE_BAR_MAX_W, "the wide bar stops at its cap");
    assert!(
        summary > bar,
        "the summary takes the leftover columns when the bar is capped"
    );
}

/// Model telemetry reads in muted gray while the body summary keeps the
/// outcome colour, with two spaces between the two spans.
#[test]
fn test_model_telemetry_dimmed() {
    let mut record = record_of(TrajectoryRecordKind::Model, Some("deepseek-v4.1-flash"));
    record.name = Some("deepseek-v4.1-flash".into());
    record.summary = "first reply".into();
    record.outcome = RecordOutcome::Failed;
    record.failures = 1;
    record.duration_ms = 900;
    record.timing = Some(EventTiming {
        total_ms: 800,
        ttft_ms: Some(210),
        decode_ms: Some(100),
        reasoning_ms: None,
        response_ms: None,
    });
    record.usage = Some(EventUsage {
        input: Some(200),
        output: Some(20),
        cache_read: None,
        cache_write: None,
        reasoning: None,
        provenance: UsageProvenance::ALL_REPORTED,
    });
    let mut turn = turn(1, "ask");
    turn.duration_ms = 1_000;
    let detail = detail_of(record);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 200, 20), &app);
    let spans: Vec<_> = body[0].spans.iter().collect();
    let telemetry = spans
        .iter()
        .find(|span| span.content.contains("TTFT"))
        .expect("a telemetry prefix");
    assert_eq!(
        telemetry.style.fg,
        Some(Color::DarkGray),
        "the telemetry prefix reads in muted gray"
    );
    assert!(
        telemetry.content.contains("tok/s"),
        "the rate stays in the telemetry span: {telemetry:?}"
    );
    let summary = spans
        .iter()
        .find(|span| span.content.contains("first reply"))
        .expect("a body summary");
    assert_eq!(
        summary.style.fg,
        Some(Color::Red),
        "the body summary keeps the outcome colour"
    );
    let text = lines_text(from_ref(&body[0]));
    assert!(
        text.contains("  first reply"),
        "two spaces separate telemetry from the body: {text:?}"
    );
    assert!(
        body[0].width() <= 200,
        "the row stays inside its terminal width: {text:?}"
    );
}

/// The turn layout is built once per turn content, reused on the next
/// identical frame, and rebuilt when a same-length record changes.
#[test]
fn test_layout_cache_reuses() {
    let mut record = record_of(TrajectoryRecordKind::Tool, Some("bash"));
    record.name = Some("bash".into());
    record.summary = "first run".into();
    record.start_ms = 0;
    record.duration_ms = 100;
    let mut turn = turn(1, "cache");
    turn.duration_ms = 100;
    let app = app();
    let detail = detail_of(record.clone());
    let (first_header, first_body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 120, 20), &app);
    assert_eq!(
        app.ui.panes.trajectory.layout_build_count(),
        1,
        "the first frame builds"
    );
    let (_, second_body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 120, 20), &app);
    assert_eq!(
        app.ui.panes.trajectory.layout_build_count(),
        1,
        "an unchanged frame reuses the cached layout"
    );
    assert_eq!(lines_text(&first_body), lines_text(&second_body));

    let mut changed = record;
    changed.duration_ms = 20_000;
    changed.outcome = RecordOutcome::Failed;
    changed.failures = 1;
    let detail = detail_of(changed);
    let (changed_header, changed_body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 120, 20), &app);
    assert_eq!(
        app.ui.panes.trajectory.layout_build_count(),
        2,
        "changed record content rebuilds the layout at the same record count"
    );
    let new_body = lines_text(&changed_body);
    assert!(
        new_body.contains("[failed]"),
        "the row's outcome updates: {new_body:?}"
    );
    assert!(
        !new_body
            .trim_end()
            .ends_with(detect_glyph_set().gate_blocked()),
        "and the old trailing failure symbol stays gone: {new_body:?}"
    );
    let ruler = |header: &[Line<'static>]| -> Option<String> {
        header
            .iter()
            .map(|l| lines_text(from_ref(l)))
            .find(|l| l.matches('·').count() > 4)
    };
    assert_ne!(
        ruler(&first_header),
        ruler(&changed_header),
        "the ruler rescales with the changed record"
    );
}

/// A large turn renders in one pass: the body never holds more than the
/// viewport, and the per-frame layout stays within a generous budget.
#[test]
fn test_large_turn_renders_bounded() {
    for count in [300usize, 3_000, 10_000] {
        let mut records = Vec::with_capacity(count);
        for index in 0..count {
            let mut record = record_of(TrajectoryRecordKind::Tool, Some("bash"));
            record.name = Some("bash".into());
            record.summary = format!("step {index}");
            record.start_ms = index as u64 * 100;
            record.duration_ms = 50;
            records.push(record);
        }
        let mut turn = turn(1, "big");
        turn.duration_ms = count as u64 * 100;
        let detail = detail_of_all(records);
        let app = app();
        let started = Instant::now();
        let (_, body, _, _) =
            detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 120, 24), &app);
        let elapsed = started.elapsed();
        assert!(
            body.len() <= 24,
            "{count} records rendered {} body rows",
            body.len()
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "{count} records took {elapsed:?}"
        );
    }
}

/// A model reply keeps its own columns: telemetry gives up the full split
/// first, then the rate, and clears only when even the wait would crowd the
/// body.
#[test]
fn test_timing_survives_narrow() {
    let mut record = record_of(TrajectoryRecordKind::Model, Some("deepseek-v4.1-flash"));
    record.name = Some("deepseek-v4.1-flash".into());
    record.summary = "first reply".into();
    record.duration_ms = 900;
    record.timing = Some(EventTiming {
        total_ms: 800,
        ttft_ms: Some(210),
        decode_ms: Some(100),
        reasoning_ms: None,
        response_ms: None,
    });
    record.usage = Some(EventUsage {
        input: Some(200),
        output: Some(20),
        cache_read: None,
        cache_write: None,
        reasoning: None,
        provenance: UsageProvenance::ALL_REPORTED,
    });
    let detail = detail_of(record);
    let app = app();
    let row_at = |width: u16| {
        let (_, body, _, _) = detail::draw_turn_detail(
            &turn(1, "ask"),
            &detail,
            0,
            Rect::new(0, 0, width, 20),
            &app,
        );
        lines_text(&body)
    };
    let narrow = row_at(100);
    assert!(
        narrow.contains("first reply"),
        "the body stays visible: {narrow:?}"
    );
    assert!(
        narrow.contains("TTFT 210ms"),
        "the minimal wait stays when the compact split cannot fit: {narrow:?}"
    );
    assert!(
        !narrow.contains("tok/s"),
        "the rate yields before the wait: {narrow:?}"
    );
    let medium = row_at(160);
    assert!(
        medium.contains("TTFT 210ms") && medium.contains("tok/s"),
        "the compact split keeps the wait and rate: {medium:?}"
    );
    assert!(
        medium.contains("first reply"),
        "the body keeps its columns beside the compact split: {medium:?}"
    );
    assert!(
        !medium.contains(" in / "),
        "the full split degrades before crowding the body: {medium:?}"
    );
    let wide = row_at(260);
    assert!(
        wide.contains("200 in / 20 out"),
        "the full split returns when the summary column is wide: {wide:?}"
    );
}

/// The telemetry prefix keeps to forty-five percent of the summary column, so
/// a long model reply keeps at least fifty-five percent when the full split
/// degrades to the compact one.
#[test]
fn test_model_summary_width() {
    let mut record = record_of(TrajectoryRecordKind::Model, Some("deepseek-v4.1-flash"));
    record.name = Some("deepseek-v4.1-flash".into());
    record.summary =
        "a long model reply that keeps its own columns readable even beside a failed tag".into();
    record.duration_ms = 900;
    record.timing = Some(EventTiming {
        total_ms: 800,
        ttft_ms: Some(210),
        decode_ms: Some(100),
        reasoning_ms: Some(300),
        response_ms: Some(400),
    });
    record.usage = Some(EventUsage {
        input: Some(200),
        output: Some(20),
        cache_read: None,
        cache_write: None,
        reasoning: None,
        provenance: UsageProvenance::ALL_REPORTED,
    });
    let records = vec![record.clone()];
    let detail = detail_of(record.clone());
    let mut turn = turn(1, "ask");
    turn.duration_ms = 1_000;
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 160, 20), &app);
    let (_, summary_w) = layout_widths_for_test(&records, 160);
    let telemetry = body[0]
        .spans
        .iter()
        .find(|span| span.content.contains("TTFT"))
        .expect("a compact telemetry prefix");
    let summary = body[0]
        .spans
        .iter()
        .find(|span| span.content.contains("a long model reply"))
        .expect("the model reply");
    assert!(
        UnicodeWidthStr::width(telemetry.content.as_ref()) <= summary_w * 45 / 100,
        "telemetry stays within forty-five percent: {:?}",
        telemetry.content
    );
    assert!(
        UnicodeWidthStr::width(summary.content.as_ref()) >= summary_w * 55 / 100,
        "the reply keeps at least fifty-five percent: {:?}",
        summary.content
    );
    let text = lines_text(from_ref(&body[0]));
    assert!(text.contains("TTFT 210ms"), "the wait stays: {text:?}");
    assert!(text.contains("tok/s"), "the rate stays: {text:?}");
    assert!(!text.contains(" in / "), "full metrics give way: {text:?}");

    let mut failed = record;
    failed.outcome = RecordOutcome::Failed;
    failed.failures = 1;
    let failed_records = vec![failed.clone()];
    let failed_detail = detail_of(failed);
    let (_, failed_body, _, _) =
        detail::draw_turn_detail(&turn, &failed_detail, 0, Rect::new(0, 0, 200, 20), &app);
    let (_, failed_summary_w) = layout_widths_for_test(&failed_records, 200);
    let failed_telemetry = failed_body[0]
        .spans
        .iter()
        .find(|span| span.content.contains("TTFT"))
        .expect("a compact telemetry prefix beside the failed tag");
    let failed_reply = failed_body[0]
        .spans
        .iter()
        .find(|span| span.content.contains("a long model reply"))
        .expect("the model reply beside the failed tag");
    assert!(
        UnicodeWidthStr::width(failed_telemetry.content.as_ref()) <= failed_summary_w * 45 / 100,
        "failed telemetry stays within forty-five percent: {:?}",
        failed_telemetry.content
    );
    assert!(
        UnicodeWidthStr::width(failed_reply.content.as_ref()) >= failed_summary_w * 55 / 100,
        "the failed reply keeps its body width: {:?}",
        failed_reply.content
    );

    let (_, tight_body, _, _) =
        detail::draw_turn_detail(&turn, &failed_detail, 0, Rect::new(0, 0, 160, 20), &app);
    let (_, tight_summary_w) = layout_widths_for_test(&failed_records, 160);
    let tight_text = lines_text(from_ref(&tight_body[0]));
    let tight_reply = tight_body[0]
        .spans
        .iter()
        .find(|span| span.content.contains("a long model reply"))
        .expect("the model reply keeps its columns beside the failed tag");
    assert!(
        tight_text.contains("TTFT 210ms") && !tight_text.contains("tok/s"),
        "the wait stays while the compact split clears beside the failed reply: {tight_text:?}"
    );
    assert!(
        UnicodeWidthStr::width(tight_reply.content.as_ref()) >= tight_summary_w * 55 / 100,
        "the tight failed reply keeps its body width: {:?}",
        tight_reply.content
    );
}

/// A short call keeps a duration floor on its eighth-block width so a 40ms
/// call and a 156ms call do not draw the same hairline on a wide axis.
#[test]
fn test_timeline_subcell_bins() {
    let mut span = record_of(TrajectoryRecordKind::Tool, Some("bash"));
    span.start_ms = 0;
    span.duration_ms = 100_000;
    let axis = ActiveAxis::new(from_ref(&span));
    let glyphs = detect_glyph_set();
    let short = positioned_bar(0, 40, &axis, 50);
    let medium = positioned_bar(0, 156, &axis, 50);
    assert_eq!(
        short.chars().next(),
        Some(glyphs.timeline_bar_partial(1)),
        "40ms reads as one eighth: {short:?}"
    );
    assert_eq!(
        medium.chars().next(),
        Some(glyphs.timeline_bar_partial(3)),
        "156ms reads as three eighths: {medium:?}"
    );
    assert_ne!(short, medium, "the two short calls stay distinguishable");
}

/// The ruler keeps the top span unmarked and gives a scrolled viewport its
/// first-row offset plus a plus-prefixed visible span.
#[test]
fn test_ruler_offset_label() {
    let top = ruler_line_at(55_200, 0, 2, 80);
    let top_text = lines_text(from_ref(&top));
    assert!(
        top_text.contains("0s"),
        "the top starts at zero: {top_text:?}"
    );
    assert!(
        top_text.contains("55.2s") && !top_text.contains("+55.2s"),
        "the top span carries no plus: {top_text:?}"
    );
    let scrolled = ruler_line_at(55_200, 724_000, 2, 80);
    let scrolled_text = lines_text(from_ref(&scrolled));
    assert!(
        scrolled_text.contains("12m 4s"),
        "a scrolled ruler names the first row's offset: {scrolled_text:?}"
    );
    assert!(
        scrolled_text.contains("+55.2s"),
        "a scrolled span carries the plus: {scrolled_text:?}"
    );
}

/// A scrolled viewport wires the first visible row's start into the ruler.
#[test]
fn test_scrolled_ruler_in_view() {
    let mut records = Vec::new();
    for i in 0..14u64 {
        let mut record = record_of(TrajectoryRecordKind::Tool, Some("bash"));
        record.name = Some("bash".into());
        record.summary = format!("row {i}");
        record.start_ms = i * 60_000;
        record.duration_ms = 1_000;
        records.push(record);
    }
    let mut turn = turn(1, "long");
    turn.duration_ms = 840_000;
    let detail = detail_of_all(records);
    let app = app();
    let (header, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 13, Rect::new(0, 0, 120, 14), &app);
    let ruler = header
        .iter()
        .map(|line| lines_text(from_ref(line)))
        .find(|line| line.matches('·').count() > 4)
        .expect("a ruler line");
    let first = lines_text(from_ref(&body[0]));
    let row = (0..14usize)
        .rev()
        .find(|i| first.contains(&format!("row {i}")))
        .expect("the first visible row is named");
    assert!(row > 0, "the viewport has scrolled: {first:?}");
    let offset = format_span_ms(row as u64 * 60_000);
    assert!(
        ruler.contains(&offset),
        "the ruler names the first visible row offset {offset:?}: {ruler:?}"
    );
    assert!(
        ruler.contains('+'),
        "the scrolled span carries a plus: {ruler:?}"
    );
}

/// The slow bar is a fixed budget per record kind; kinds that have their own
/// filter, such as agents and compaction, never count as slow.
#[test]
fn test_slow_thresholds() {
    assert_eq!(slow_threshold_ms(TrajectoryRecordKind::Tool), Some(10_000));
    assert_eq!(slow_threshold_ms(TrajectoryRecordKind::Model), Some(30_000));
    assert_eq!(slow_threshold_ms(TrajectoryRecordKind::Memory), Some(2_000));
    for kind in [
        TrajectoryRecordKind::Context,
        TrajectoryRecordKind::Agent,
        TrajectoryRecordKind::Cache,
        TrajectoryRecordKind::Hook,
        TrajectoryRecordKind::Compaction,
        TrajectoryRecordKind::Error,
        TrajectoryRecordKind::Storage,
    ] {
        assert_eq!(slow_threshold_ms(kind), None, "{kind:?}");
    }

    let with_duration = |kind, duration_ms| {
        let mut record = record_of(kind, None);
        record.duration_ms = duration_ms;
        record
    };
    let records = vec![
        with_duration(TrajectoryRecordKind::Tool, 9_999),
        with_duration(TrajectoryRecordKind::Tool, 10_000),
        with_duration(TrajectoryRecordKind::Model, 29_999),
        with_duration(TrajectoryRecordKind::Model, 30_000),
        with_duration(TrajectoryRecordKind::Memory, 1_999),
        with_duration(TrajectoryRecordKind::Memory, 2_000),
        with_duration(TrajectoryRecordKind::Agent, 60_000),
        with_duration(TrajectoryRecordKind::Compaction, 60_000),
    ];
    let facts = TurnFacts::of(&records);
    assert_eq!(facts.slow_rows, 3);
    assert_eq!(
        filter::visible_indices(&records, RecordFilter::Slow),
        vec![1, 3, 5]
    );
}

/// The level 1 footer offers paging only when the active list is longer than
/// the rows on screen, while keeping the filter key beside it.
#[test]
fn test_footer_pages_long_turn() {
    let mut turn = turn(1, "footer");
    turn.duration_ms = 100;
    let app = app();
    let long = detail_of_all(vec![record_of(TrajectoryRecordKind::Tool, None); 20]);
    let (_, _, footer, _) =
        detail::draw_turn_detail(&turn, &long, 0, Rect::new(0, 0, 100, 10), &app);
    let text = lines_text(&footer);
    assert!(
        text.contains("page"),
        "the long list offers paging: {text:?}"
    );
    assert!(
        text.contains("filter"),
        "the filter key stays in the detail footer: {text:?}"
    );
    let short = detail_of_all(vec![record_of(TrajectoryRecordKind::Tool, None); 2]);
    let (_, _, footer, _) =
        detail::draw_turn_detail(&turn, &short, 0, Rect::new(0, 0, 100, 20), &app);
    let text = lines_text(&footer);
    assert!(
        !text.contains("page"),
        "a list that fits one screen hides the paging hint: {text:?}"
    );
}

/// The display width of the bar drawn in one rendered timeline row.
fn rendered_bar_width(line: &Line<'static>) -> usize {
    let marks = bar_marks();
    line.spans
        .iter()
        .filter(|span| {
            let text = span.content.as_ref();
            text.chars().all(|c| c == ' ' || marks.contains(&c))
                && text.chars().any(|c| marks.contains(&c))
        })
        .max_by_key(|span| span.content.chars().count())
        .map(|span| span.content.chars().filter(|c| marks.contains(c)).count())
        .expect("a bar span")
}

/// A long multi-page turn scales each visible row's bar to the viewport
/// slice, not the whole-turn axis: first-screen records whose durations
/// differ must not collapse to the same one-column mark.
#[test]
fn test_viewport_scales_bars() {
    let mut records = Vec::with_capacity(338);
    let mut start = 0u64;
    for dur in [54u64, 287, 1_500, 4_500] {
        let mut record = record_of(TrajectoryRecordKind::Tool, Some("bash"));
        record.start_ms = start;
        record.duration_ms = dur;
        records.push(record);
        start += dur;
    }
    while records.len() < 12 {
        let mut record = record_of(TrajectoryRecordKind::Tool, Some("bash"));
        record.start_ms = start;
        record.duration_ms = 10;
        records.push(record);
        start += 10;
    }
    let total_span = 20 * 60 * 1000 + 45 * 1000;
    let tail = 338 - records.len();
    for i in 0..tail {
        let mut record = record_of(TrajectoryRecordKind::Tool, Some("bash"));
        record.start_ms = 7_000 + (total_span - 10 - 7_000) * i as u64 / (tail as u64 - 1);
        record.duration_ms = 10;
        records.push(record);
    }
    assert_eq!(records.len(), 338);
    assert_eq!(
        records.last().expect("last record").start_ms + 10 - records[0].start_ms,
        total_span,
        "the turn spans 20m 45s"
    );
    let mut turn = turn(1, "long turn");
    turn.duration_ms = total_span;
    let detail = detail_of_all(records);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 0, Rect::new(0, 0, 140, 18), &app);
    assert!(body.len() >= 4, "the first screen shows four rows");
    let widths: Vec<usize> = body.iter().take(4).map(rendered_bar_width).collect();
    assert!(
        widths.windows(2).all(|pair| pair[0] < pair[1]),
        "bar widths strictly increase across the first screen: {widths:?}"
    );
    let mut unique = widths.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), 4, "all four widths differ: {widths:?}");
}

/// A viewport slice anchors its axis at the first visible interval: idle time
/// before the slice does not widen the active span.
#[test]
fn test_visible_axis_anchors_slice() {
    let mut first = record_of(TrajectoryRecordKind::Tool, None);
    first.start_ms = 600_000;
    first.duration_ms = 1_000;
    let mut second = record_of(TrajectoryRecordKind::Tool, None);
    second.start_ms = 601_000;
    second.duration_ms = 1_000;
    let axis = ActiveAxis::from_visible([&first, &second]);
    assert_eq!(axis.total(), 2_000, "the slice spans its own two seconds");
    assert_eq!(
        axis.map(600_000),
        0,
        "the first visible interval starts the axis"
    );
}

/// A page of zero-duration rows keeps the full-turn axis positions instead
/// of collapsing every mark onto the first column.
#[test]
fn test_instant_page_spreads_marks() {
    let mark = detect_glyph_set().timeline_instant();
    let mut records = Vec::new();
    let mut span = record_of(TrajectoryRecordKind::Tool, Some("bash"));
    span.start_ms = 0;
    span.duration_ms = 100_000;
    records.push(span);
    for i in 1..=20u64 {
        let mut instant = record_of(TrajectoryRecordKind::Context, None);
        instant.start_ms = 5_000 * i;
        instant.duration_ms = 0;
        instant.duration_measured = false;
        records.push(instant);
    }
    let mut turn = turn(1, "long turn");
    turn.duration_ms = 100_000;
    let detail = detail_of_all(records);
    let app = app();
    let (_, body, _, _) =
        detail::draw_turn_detail(&turn, &detail, 20, Rect::new(0, 0, 120, 12), &app);
    let columns: Vec<usize> = body
        .iter()
        .filter_map(|line| lines_text(from_ref(line)).chars().position(|c| c == mark))
        .collect();
    assert!(
        columns.len() >= 2,
        "the page draws instant marks: {columns:?}"
    );
    let mut unique = columns.clone();
    unique.sort_unstable();
    unique.dedup();
    assert!(
        unique.len() > 1,
        "instants on the page keep distinct columns: {columns:?}"
    );
}

/// An idle compaction names its own origin, while an in-turn or manual fold
/// keeps the context compacted line.
#[test]
fn test_idle_compaction_line() {
    let mut t = turn(2, "after idle");
    t.tokens_in = Some(10);
    t.tokens_out = Some(5);
    t.cache_read = Some(0);
    t.duration_ms = 100;
    t.boundary_before = vec![TurnBoundary::Compacted(Box::new(CompactedBoundary {
        checkpoint_id: "01J9GS104V3YSESZ8SDQHB9HT1".into(),
        pre_tokens: 128_000,
        post_tokens: 32_000,
        at_secs: 0,
        duration_ms: None,
        count: 1,
        idle: true,
    }))];
    let view = TrajectoryView {
        tokens_in: Some(10),
        tokens_out: Some(5),
        model: "model".into(),
        ..view(vec![TrajectoryRow::Turn(t)])
    };
    let (_, body, _, _) = draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 200, 20),
    );
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("  ── idle compacted 128k → 32k ·"),
        "the separator names the idle origin: {text}"
    );
    assert!(
        !text.contains("context compacted"),
        "an idle fold does not read as a manual context fold: {text}"
    );
}
