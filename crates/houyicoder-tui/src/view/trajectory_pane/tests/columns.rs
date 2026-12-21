//! Tests for the turn list's columns: what each cell states and where it sits
//! across the rows.

use houyicoder_platform::desktop::glyphs::detect_glyph_set;

use super::super::list;
use super::super::*;
use super::fixtures::{lines_text, turn, view};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Paragraph, Widget};
use std::slice::from_ref;

/// The index of the first cell matching probe, and the display column it starts
/// at. A cell is found by its content rather than by its position, so a probe
/// that stops matching fails the test instead of passing vacuously.
fn cell_of(line: &Line<'static>, probe: impl Fn(&str) -> bool) -> (usize, usize) {
    let mut col = 0usize;
    for (i, span) in line.spans.iter().enumerate() {
        if probe(span.content.as_ref()) {
            return (i, col);
        }
        col += UnicodeWidthStr::width(span.content.as_ref());
    }
    panic!("no matching cell in the row: {:?}", line.spans);
}

/// The display column where the first cell matching probe starts.
fn column_of(line: &Line<'static>, probe: impl Fn(&str) -> bool) -> usize {
    cell_of(line, probe).1
}

/// The display column where needle first appears in the line's text. Byte
/// offsets inside the spans are counted as display columns, so a glyph wider
/// than one column on an earlier span does not shift the answer.
fn text_column(line: &Line<'static>, needle: &str) -> usize {
    let mut col = 0usize;
    for span in &line.spans {
        let text = span.content.as_ref();
        if let Some(at) = text.find(needle) {
            return col + UnicodeWidthStr::width(&text[..at]);
        }
        col += UnicodeWidthStr::width(text);
    }
    panic!("no {needle:?} in the row: {:?}", line.spans);
}

/// The token column starts at the same display column whatever the title holds,
/// so a wide-glyph title cannot shift the numbers on the rows below it.
#[test]
fn test_columns_hold_across_titles() {
    let turn = |n: usize, title: &str| TrajectoryTurn {
        tokens_in: Some(1_200),
        tokens_out: Some(500),
        duration_ms: 100,
        ..turn(n, title)
    };
    let view = TrajectoryView {
        models_used: 2,
        tokens_in: Some(2_400),
        tokens_out: Some(1_000),
        ..view(vec![
            TrajectoryRow::Turn(turn(1, "宽的标题")),
            TrajectoryRow::Turn(turn(2, "ascii")),
        ])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 200, 10),
    );
    // The token column is found by the cell that carries the in/out counts,
    // not by a glyph that may be reworded: a probe that no longer matches
    // would silently make this assertion vacuous.
    assert_eq!(
        column_of(&body[0], |c| c.contains(" in ")),
        column_of(&body[1], |c| c.contains(" in ")),
        "the token column sits at one display column on both rows"
    );
}

/// A title that fills its column still leaves a gap before the token cell, so
/// the ellipsis cannot glue onto the numbers.
#[test]
fn test_title_keeps_gap() {
    let view = TrajectoryView {
        tokens_in: Some(1_200),
        tokens_out: Some(45),
        ..view(vec![TrajectoryRow::Turn(TrajectoryTurn {
            title: "a title that fills the whole title column".into(),
            tokens_in: Some(1_200),
            tokens_out: Some(45),
            duration_ms: 100,
            ..turn(1, "unused")
        })])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 160, 10),
    );
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        !text.contains("…1.2k"),
        "the ellipsis is not glued to the token cell: {text}"
    );
    let (title_cell, _) = cell_of(&body[0], |c| c.contains(detect_glyph_set().ellipsis()));
    assert!(
        body[0].spans[title_cell].content.ends_with(' '),
        "the truncated title keeps a gap before the next cell: {text}"
    );
}

/// The token column is sized to its widest row, so a session that reached the
/// millions cannot push the columns after it out of line, and a million or more
/// rolls up to m rather than printing hundreds of thousands off a thousands
/// count.
#[test]
fn test_token_column_sized() {
    let mk = |n: usize, tin: usize, tout: usize| TrajectoryTurn {
        tokens_in: Some(tin),
        tokens_out: Some(tout),
        duration_ms: 100,
        ..turn(n, "title")
    };
    let view = TrajectoryView {
        tokens_in: Some(1_117_800),
        tokens_out: Some(2_700),
        ..view(vec![
            TrajectoryRow::Turn(mk(1, 1_117_800, 2_700)),
            TrajectoryRow::Turn(mk(2, 1_200, 45)),
        ])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 160, 20),
    );
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("1.1m in 2.7k out"),
        "a million or more rolls up to m: {text}"
    );
    assert!(
        !text.contains("1117800"),
        "the full count is gone once the short figure carries the magnitude: {text}"
    );
    assert_eq!(
        column_of(&body[0], |c| c.contains("100ms")),
        column_of(&body[1], |c| c.contains("100ms")),
        "the rows close at one display column whatever the token counts"
    );
    assert!(
        !text.contains(detect_glyph_set().gate_open()),
        "a clean turn carries no trailing checkmark: {text}"
    );
}

/// A row that carried no cache ratio, no reasoning, and no call count spends no
/// width on those columns, so the figures it does have sit together instead of
/// being separated by a stretch of blanks.
#[test]
fn test_empty_columns_dropped() {
    let view = TrajectoryView {
        tokens_in: Some(1_000),
        tokens_out: Some(200),
        ..view(vec![TrajectoryRow::Turn(TrajectoryTurn {
            tokens_in: Some(1_000),
            tokens_out: Some(200),
            duration_ms: 100,
            ..turn(1, "title")
        })])
    };
    // Below the call column's own width gate, so the only columns left are the
    // ones whose figures this turn has.
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 90, 10),
    );
    let (ti, tcol) = cell_of(&body[0], |c| c.contains(" in "));
    let tw = UnicodeWidthStr::width(body[0].spans[ti].content.as_ref());
    assert_eq!(
        column_of(&body[0], |c| c.contains("ms")),
        tcol + tw,
        "the duration follows the token cell directly when nothing between them has a figure"
    );
    // At a width where the reasoning column's own gate passes, a session whose
    // turns never reported reasoning still spends no width on it: the token
    // cell, the call cell, and the duration are adjacent.
    let (_, wide, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 200, 10),
    );
    let (wi, wcol) = cell_of(&wide[0], |c| c.contains(" in "));
    let ww = UnicodeWidthStr::width(wide[0].spans[wi].content.as_ref());
    let (ci, _) = cell_of(&wide[0], |c| c.trim() == "direct");
    let cw = UnicodeWidthStr::width(wide[0].spans[ci].content.as_ref());
    assert_eq!(
        column_of(&wide[0], |c| c.contains("ms")),
        wcol + ww + cw,
        "no column is reserved between the figures this turn has"
    );
}

/// When one row carries a figure and another does not, the column stays for
/// both, so the columns of the row below the filled one stay in line with it.
#[test]
fn test_column_held_when_blank() {
    let view = TrajectoryView {
        tokens_in: Some(2_000),
        tokens_out: Some(400),
        cache_read: Some(900),
        ..view(vec![
            TrajectoryRow::Turn(TrajectoryTurn {
                tokens_in: Some(1_000),
                tokens_out: Some(200),
                cache_read: Some(900),
                reasoning_tokens: Some(50),
                duration_ms: 100,
                ..turn(1, "measured")
            }),
            TrajectoryRow::Turn(TrajectoryTurn {
                tokens_in: Some(1_000),
                tokens_out: Some(200),
                cache_read: Some(0),
                duration_ms: 100,
                ..turn(2, "unmeasured")
            }),
        ])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 200, 20),
    );
    assert_eq!(
        column_of(&body[0], |c| c.contains("ms")),
        column_of(&body[1], |c| c.contains("ms")),
        "the row without the figure keeps the column the row above it filled"
    );
}

/// A model id wider than its column is cut with an ellipsis, and the cells
/// after it stay in line on both rows.
#[test]
fn test_long_model_cut() {
    let mk = |n: usize, model: &str| TrajectoryTurn {
        tokens_in: Some(1_000),
        tokens_out: Some(200),
        models: vec![model.to_string()],
        duration_ms: 100,
        ..turn(n, "title")
    };
    let view = TrajectoryView {
        models_used: 2,
        tokens_in: Some(2_000),
        tokens_out: Some(400),
        ..view(vec![
            TrajectoryRow::Turn(mk(1, "qwen3.7-max")),
            TrajectoryRow::Turn(mk(2, "a-model-id-far-longer-than-its-column")),
        ])
    };
    let (_, body, _, _) = list::draw_turn_list(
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
        text.contains(detect_glyph_set().ellipsis()),
        "an id wider than its column is cut: {text}"
    );
    assert_eq!(
        column_of(&body[0], |c| c.contains("ms")),
        column_of(&body[1], |c| c.contains("ms")),
        "the duration stays put whatever the id length"
    );
}

/// The two token counts are subcolumns of one cell: the in and out keywords
/// hold the same display column on every row, so the numbers line up whatever
/// each figure is wide. A short figure is padded onto its subcolumn rather
/// than left where it lands.
///
/// The two rows deliberately differ in figure width on both counts: with
/// figures of one width the two subcolumns have one width between them, and a
/// left-aligned cell would hold the same columns, so the assertions below
/// would pass without the code under test.
#[test]
fn test_token_columns_hold() {
    let mk = |n: usize, tin: usize, tout: usize| TrajectoryTurn {
        tokens_in: Some(tin),
        tokens_out: Some(tout),
        duration_ms: 100,
        ..turn(n, "title")
    };
    let view = TrajectoryView {
        tokens_in: Some(1_117_800),
        tokens_out: Some(2_700),
        ..view(vec![
            TrajectoryRow::Turn(mk(1, 1_117_800, 2_700)),
            TrajectoryRow::Turn(mk(2, 45, 5)),
        ])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 160, 20),
    );
    assert_eq!(
        text_column(&body[0], " in "),
        text_column(&body[1], " in "),
        "the in keyword holds one display column across rows: {}",
        lines_text(&body)
    );
    assert_eq!(
        text_column(&body[0], " out"),
        text_column(&body[1], " out"),
        "the out keyword holds one display column across rows: {}",
        lines_text(&body)
    );
    assert!(
        lines_text(from_ref(&body[1])).contains("  45 in    5 out"),
        "the short counts sit on their subcolumns: {}",
        lines_text(&body)
    );
}

/// A session with no failures states the count quietly, and a count above zero
/// keeps the red that draws the eye to it.
#[test]
fn test_header_fail_count_color() {
    let rows = |failures: usize| TrajectoryView {
        failures,
        tokens_in: Some(1_000),
        tokens_out: Some(200),
        ..view(vec![TrajectoryRow::Turn(TrajectoryTurn {
            tokens_in: Some(1_000),
            tokens_out: Some(200),
            tool_fail: failures,
            duration_ms: 100,
            ..turn(1, "title")
        })])
    };
    let failures_cell = |failures: usize| {
        let (header, _, _, _) = list::draw_turn_list(
            &TrajectoryPaneState::default(),
            &rows(failures),
            0,
            Rect::new(0, 0, 160, 10),
        );
        header[0]
            .spans
            .iter()
            .find(|span| span.content.contains("fail"))
            .map(|span| span.style.fg)
    };
    assert_eq!(
        failures_cell(0),
        None,
        "a session with no failures hides the zero count"
    );
    assert_eq!(
        failures_cell(2),
        Some(Some(Color::Red)),
        "a failure count above zero keeps its red"
    );
}

/// A live session with no calls, failures, or elapsed time keeps the turn
/// count and hides the three zero segments.
#[test]
fn test_header_hides_zero_counts() {
    let view = TrajectoryView {
        total_turns: 2,
        ..view(vec![TrajectoryRow::Turn(turn(1, "one"))])
    };
    let (header, _, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 160, 10),
    );
    let head = lines_text(&header);
    assert!(head.contains("2 turns"), "turn count stays: {head}");
    assert!(!head.contains("call"), "zero calls hidden: {head}");
    assert!(!head.contains("fail"), "zero failures hidden: {head}");
    assert!(!head.contains("total"), "zero duration hidden: {head}");
}

/// A session that has run no turns yet says so in the body: an empty area
/// under the header would read as a list that failed to load.
#[test]
fn test_empty_session_states_none() {
    let (header, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view(vec![]),
        0,
        Rect::new(0, 0, 160, 10),
    );
    let head = lines_text(&header);
    assert!(head.contains('m'), "the model line stays: {head}");
    for label in ["0 turns", "0 calls", "0 fails", "total"] {
        assert!(!head.contains(label), "empty header hides {label}: {head}");
    }
    assert!(
        lines_text(&body).contains("no turns recorded yet"),
        "an empty list states that it is empty: {}",
        lines_text(&body)
    );
}

/// A count of one is stated in the singular, on the row and in the session
/// header, so a single call does not read as a defect.
#[test]
fn test_counts_read_singular() {
    let view = TrajectoryView {
        total_turns: 1,
        tool_calls: 1,
        tokens_in: Some(1_200),
        tokens_out: Some(45),
        ..view(vec![TrajectoryRow::Turn(TrajectoryTurn {
            tokens_in: Some(1_200),
            tokens_out: Some(45),
            tool_count: 1,
            duration_ms: 100,
            ..turn(1, "title")
        })])
    };
    let (header, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 160, 10),
    );
    let head: String = header
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    let text: String = body
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.content.as_ref())
        .collect();
    assert!(
        text.contains("1 call") && !text.contains("1 calls"),
        "the row counts one call: {text}"
    );
    assert!(
        head.contains("1 turn ·") && !head.contains("1 turns"),
        "the header counts one turn: {head}"
    );
    assert!(
        head.contains("1 call") && !head.contains("1 calls"),
        "the header counts one call: {head}"
    );
}

/// A turn that switched models keeps the switch visible in the model cell: the
/// cell names the first id and counts the rest, so a long first id cannot
/// spend the whole column and hide that a second model ran.
#[test]
fn test_model_cell_names_switch() {
    let turn = TrajectoryTurn {
        models: vec![
            "deepseek-v4-pro-0813".to_string(),
            "deepseek-v4.1-flash".to_string(),
        ],
        duration_ms: 100,
        ..turn(1, "long answer")
    };
    let view = TrajectoryView {
        models_used: 2,
        ..view(vec![TrajectoryRow::Turn(turn)])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 200, 10),
    );
    let text: String = body[0].spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(
        text.contains("+1"),
        "the model cell hides the second model: {text}"
    );
    assert!(
        !text.contains("deepseek-v4-pro-0813,deepseek"),
        "the cell still joins every id and truncates: {text}"
    );
}

/// A model keeps its vendor prefix and only loses a gateway route or a
/// trailing snapshot date, so the name still says whose model it is.
#[test]
fn test_model_names_keep_vendor() {
    assert_eq!(
        display_model_id("deepseek-v4-pro-0813"),
        "deepseek-v4-pro-0813"
    );
    assert_eq!(
        display_model_id("deepseek-v4.1-flash"),
        "deepseek-v4.1-flash"
    );
    assert_eq!(display_model_id("qwen3.8-max"), "qwen3.8-max");
    assert_eq!(
        display_model_id("openrouter/deepseek/deepseek-v4.1-flash"),
        "deepseek-v4.1-flash"
    );
    assert_eq!(
        display_model_id("claude-sonnet-4-20250514"),
        "claude-sonnet-4",
        "a snapshot date is dropped when the id does not fit"
    );
}

/// Every row of the turn list ends inside the terminal and keeps its outcome:
/// the tail is what tells a reader the turn finished, so a column added on the
/// left must never push it off the right edge.
#[test]
fn test_turn_list_keeps_tail() {
    let turn = TrajectoryTurn {
        models: vec![
            "deepseek-v4-pro-0813".to_string(),
            "deepseek-v4.1-flash".to_string(),
        ],
        model_chain: vec![
            "deepseek-v4-pro-0813".to_string(),
            "deepseek-v4.1-flash".to_string(),
        ],
        tokens_in: Some(432_200),
        tokens_out: Some(10_300),
        cache_read: Some(333_000),
        cache_write: Some(0),
        usage_provenance: UsageProvenance::ALL_REPORTED,
        reasoning_tokens: Some(4_200),
        reasoning_ms: Some(63_000),
        tool_count: 20,
        tool_fail: 6,
        duration_ms: 390_000,
        success: true,
        ..turn(1, "长上下文模型和多轮对话会产生大量 KV cache，这段标题很长")
    };
    let view = TrajectoryView {
        models_used: 2,
        model: "2 models".into(),
        ..view(vec![TrajectoryRow::Turn(turn)])
    };
    for width in [100u16, 120, 130, 160] {
        let (_, body, _, _) = list::draw_turn_list(
            &TrajectoryPaneState::default(),
            &view,
            0,
            Rect::new(0, 0, width, 10),
        );
        let text: String = body[0].spans.iter().map(|s| s.content.as_ref()).collect();
        let shown = UnicodeWidthStr::width(text.as_str());
        assert!(
            shown <= width as usize,
            "row wider than the terminal at {width}: {shown} > {width}: {text:?}"
        );
        let set = detect_glyph_set();
        let tail = text.trim_end();
        assert!(
            !tail.ends_with(set.gate_open()),
            "a clean turn carries no trailing checkmark at {width} columns: {text:?}"
        );
        assert!(
            tail.ends_with("6m 30s"),
            "the duration must survive at {width} columns: {text:?}"
        );
        assert!(
            text.contains("6 fails"),
            "the failure count must survive at {width} columns: {text:?}"
        );
    }
}

/// The display column where needle first starts, read from the cells ratatui
/// actually drew. A cell that measures one width but draws another shows up
/// here as a column the width measure would not have predicted.
fn rendered_column(buf: &Buffer, y: u16, needle: &str) -> Option<u16> {
    let area = *buf.area();
    let chars: Vec<char> = needle.chars().collect();
    'cells: for x in 0..area.width {
        if x as usize + chars.len() > area.width as usize {
            break;
        }
        for (i, ch) in chars.iter().enumerate() {
            let symbol = buf
                .cell(Position::new(x + i as u16, y))
                .map(|c| c.symbol())
                .unwrap_or("");
            if symbol != ch.to_string().as_str() {
                continue 'cells;
            }
        }
        return Some(x);
    }
    None
}

/// The last non-blank cell of a row.
fn last_drawn_column(buf: &Buffer, y: u16) -> u16 {
    let area = *buf.area();
    let mut last = 0u16;
    for x in 0..area.width {
        if let Some(cell) = buf.cell(Position::new(x, y))
            && !cell.symbol().trim().is_empty()
        {
            last = x;
        }
    }
    last
}

/// The whole table holds one vertical alignment under real rendering: a title
/// carrying a newline and double-width glyphs, cached shares, call and failure
/// counts of different digit counts, and durations of different shapes all keep
/// every column and the row's last column at the same display column. The
/// row is drawn to a real buffer, so a cell that measures one width and draws
/// another -- the newline counted as a column but dropped by the renderer -- is
/// caught where a width-only check would pass.
#[test]
fn test_columns_align_in_buffer() {
    let row = |n: usize, title: &str, calls: usize, fails: usize, cache: u64, dur: u64| {
        TrajectoryRow::Turn(TrajectoryTurn {
            tokens_in: Some(1_000),
            tokens_out: Some(200),
            cache_read: Some(cache),
            cache_write: Some(0),
            usage_provenance: UsageProvenance::ALL_REPORTED,
            tool_count: calls,
            tool_fail: fails,
            duration_ms: dur,
            ..turn(n, title)
        })
    };
    let view = TrajectoryView {
        tokens_in: Some(3_000),
        tokens_out: Some(600),
        ..view(vec![
            row(1, "Gosling:\n你说的没错，确实如此", 1, 1, 0, 5_200),
            row(2, "short", 765, 12, 996, 1_092_000),
            row(
                3,
                "a much longer title that fills the whole column",
                0,
                0,
                500,
                16_800_000,
            ),
        ])
    };
    let (_, body, _, _) = list::draw_turn_list(
        &TrajectoryPaneState::default(),
        &view,
        0,
        Rect::new(0, 0, 160, 20),
    );
    let height = body.len() as u16;
    let area = Rect::new(0, 0, 160, height);
    let mut buf = Buffer::empty(area);
    Paragraph::new(body.clone()).render(area, &mut buf);

    for needle in [" in ", " out", "cached", "call", "fail"] {
        let columns: Vec<u16> = (0..height)
            .filter_map(|y| rendered_column(&buf, y, needle))
            .collect();
        assert!(
            columns.len() >= 2,
            "{needle:?} must appear on at least two rows to compare: {columns:?}"
        );
        assert!(
            columns.windows(2).all(|w| w[0] == w[1]),
            "{needle:?} holds one display column across rows: {columns:?}"
        );
    }
    let tails: Vec<u16> = (0..height).map(|y| last_drawn_column(&buf, y)).collect();
    assert!(
        tails.windows(2).all(|w| w[0] == w[1]),
        "the last column holds one display column across rows: {tails:?}"
    );
}

/// A figure that shrinks between frames must not pull the columns after it
/// leftward. The pane keeps the widest numeric widths it has shown for the
/// rest of the visit.
#[test]
fn test_columns_keep_width() {
    let view_with = |duration_ms: u64| TrajectoryView {
        tokens_in: Some(1_200),
        tokens_out: Some(45),
        ..view(vec![TrajectoryRow::Turn(TrajectoryTurn {
            title: "turn".into(),
            tokens_in: Some(1_200),
            tokens_out: Some(45),
            duration_ms,
            ..turn(1, "turn")
        })])
    };
    let state = TrajectoryPaneState::default();
    let area = Rect::new(0, 0, 160, 4);
    let glyph_column = |view: &TrajectoryView| {
        let (_, body, _, _) = list::draw_turn_list(&state, view, 0, area);
        let height = body.len() as u16;
        let mut buf = Buffer::empty(area);
        Paragraph::new(body).render(Rect::new(0, 0, 160, height), &mut buf);
        last_drawn_column(&buf, height - 1)
    };
    let wide = view_with(750_000);
    let wide_glyph = glyph_column(&wide);
    let narrow = view_with(1_000);
    let narrow_glyph = glyph_column(&narrow);
    assert_eq!(
        wide_glyph, narrow_glyph,
        "a shorter figure keeps the columns after it in place"
    );
}

/// The floors hold for one width and history and start over when either
/// changes or the pane reopens.
#[test]
fn test_columns_reset_floors() {
    let view_with = |duration_ms: u64, generation: u64| TrajectoryView {
        history_generation: generation,
        tokens_in: Some(1_200),
        tokens_out: Some(45),
        ..view(vec![TrajectoryRow::Turn(TrajectoryTurn {
            title: "turn".into(),
            tokens_in: Some(1_200),
            tokens_out: Some(45),
            duration_ms,
            ..turn(1, "turn")
        })])
    };
    let area = |width| Rect::new(0, 0, width, 4);
    let glyph_column = |state: &TrajectoryPaneState, view: &TrajectoryView, width: u16| {
        let (_, body, _, _) = list::draw_turn_list(state, view, 0, area(width));
        let height = body.len() as u16;
        let mut buf = Buffer::empty(area(width));
        Paragraph::new(body).render(Rect::new(0, 0, width, height), &mut buf);
        last_drawn_column(&buf, height - 1)
    };
    let wide = view_with(750_000, 0);
    let narrow = view_with(1_000, 0);

    let state = TrajectoryPaneState::default();
    let wide_column = glyph_column(&state, &wide, 160);
    assert_eq!(
        glyph_column(&state, &narrow, 160),
        wide_column,
        "the floor holds within one width"
    );

    let state = TrajectoryPaneState::default();
    let wide_column = glyph_column(&state, &wide, 160);
    glyph_column(&state, &narrow, 100);
    assert_ne!(
        glyph_column(&state, &narrow, 160),
        wide_column,
        "a width change starts the floors over"
    );

    let state = TrajectoryPaneState::default();
    let wide_column = glyph_column(&state, &wide, 160);
    assert_ne!(
        glyph_column(&state, &view_with(1_000, 1), 160),
        wide_column,
        "a new history starts the floors over"
    );

    let state = TrajectoryPaneState::default();
    let wide_column = glyph_column(&state, &wide, 160);
    state.reset_column_floors();
    assert_ne!(
        glyph_column(&state, &narrow, 160),
        wide_column,
        "reopening starts the floors over"
    );
}
