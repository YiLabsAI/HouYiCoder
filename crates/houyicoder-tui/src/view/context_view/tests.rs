//! Tests for context_view, split from context_view.rs on the file-size gate.

use super::*;
use crate::composition;
use crate::composition::suggestions_for;
use crate::records::ContextDrillDown;
use crate::records::TranscriptLine;
use crate::records::{ContextFileEntry, ContextSkillEntry, ContextView};

use crate::state::App;
use crate::state::Screen;
use crate::test_harness::render_buffer;
use houyicoder_protocol::frontend::SlashCommand;
use houyicoder_protocol::frontend::context::stub_breakdown;
use houyicoder_protocol::frontend::context::{
    CasAssemblyUsage, CasIndexUsage, CasSizeUnit, CasUsage, ContextFileEntry as WireFileEntry,
    ContextSkillEntry as WireSkillEntry, DelegatedContext, ToolFootprint,
};
use houyicoder_protocol::frontend::context::{CategoryBreakdown, ContextBreakdown, GridCell};
use houyicoder_protocol::frontend::status::OccupancySource;
use ratatui::buffer::Buffer;

fn working_app() -> App {
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.run_command(SlashCommand::Context);
    app
}

/// An app showing a context grid whose drill-down carries data. The canned
/// no-session view serves an empty drill (matching the wired paths), so the
/// drill-section render tests feed their own fixture directly.
fn working_app_with_drill() -> App {
    let breakdown = stub_breakdown();
    let suggestions = composition::suggestions_for(&breakdown);
    let view = ContextView {
        breakdown: Box::new(breakdown),
        drill: ContextDrillDown {
            memory_files: vec![ContextFileEntry {
                label: "~/.houyicoder/memory/MEMORY.md".to_string(),
                tokens: 6_600,
            }],
            skills: vec![ContextSkillEntry {
                source: "claude_eco".to_string(),
                name: "design-review".to_string(),
                tokens: 360,
                announced: true,
            }],
        },
        suggestions,
    };
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.push_transcript_line(TranscriptLine::ContextGrid(view));
    app
}

fn dump(buf: &Buffer) -> String {
    let area = buf.area();
    let mut rows: Vec<String> = Vec::with_capacity(area.height as usize);
    for y in 0..area.height {
        let mut row = String::with_capacity(area.width as usize);
        for x in 0..area.width {
            row.push_str(buf.cell((x, y)).expect("cell").symbol());
        }
        rows.push(row.trim_end().to_string());
    }
    rows.join("\n")
}

#[test]
fn test_grid_inline_renders_free() {
    let app = working_app();
    let buf = render_buffer(&app, 100, 40);
    let text = dump(&buf);
    assert!(
        text.contains('\u{26C1}') || text.contains('\u{26C0}'),
        "grid ball glyph missing from inline block"
    );
    assert!(text.contains('\u{26F6}'), "free-space glyph missing");
}

#[test]
fn test_grid_inline_renders_legend() {
    let app = working_app();
    let buf = render_buffer(&app, 100, 40);
    let text = dump(&buf);
    assert!(
        text.contains("Estimated usage by category"),
        "legend header missing"
    );
}

/// Fixture: one category + one grid cell (so the empty-grid guard does not
/// short-circuit before legend_rows runs) + all optional fields None. Each
/// test overrides the field(s) it exercises.
fn base_breakdown() -> ContextBreakdown {
    ContextBreakdown {
        model: "test".into(),
        total_tokens: 100_000,
        context_window: 200_000,
        occupancy_source: None,
        auto_compact_budget_tokens: 0,
        auto_compact_enabled: false,
        categories: vec![CategoryBreakdown {
            label: "System prompt".into(),
            color_hint: 244,
            tokens: 21_900,
            is_deferred: false,
            is_reserved: false,
        }],
        // One cell so the empty-grid guard (bd.grid.is_empty() → "no data
        // yet") does not short-circuit before legend_rows runs.
        grid: vec![vec![GridCell {
            category_idx: 0,
            fullness: 1.0,
        }]],
        cache_breakpoint: None,
        memory_files: Vec::new(),
        skills: Vec::new(),
        compact_summary: None,
        cache_prefix_tokens: None,
        cache_hit_rate: None,
        tool_footprints: Vec::new(),
        delegated: None,
        cas: None,
    }
}

fn rows_text(bd: ContextBreakdown) -> String {
    let drill = ContextDrillDown::from_breakdown(&bd);
    let view = ContextView {
        breakdown: Box::new(bd),
        drill,
        suggestions: vec![],
    };
    render_as_rows(&view, usize::MAX)
        .iter()
        .map(|(p, _)| p.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Cache prefix must render even when hit rate is absent (no prior provider
/// turn). This is the stub/zero-turn PTY case — pairing the two would hide
/// the prefix line whenever rate is None. Pure fn(ContextBreakdown)->rows,
/// default-gate so a future legend_rows change that drops the field goes red.
#[test]
fn test_grid_renders_cache_prefix() {
    let mut bd = base_breakdown();
    bd.cache_prefix_tokens = Some(21_900);
    bd.cache_hit_rate = None;
    let text = rows_text(bd);
    assert!(
        text.contains("Cache prefix: 21.9k"),
        "prefix renders without rate (decoupled):\n{text}"
    );
    assert!(
        !text.contains("hit rate"),
        "no rate suffix when hit_rate is None:\n{text}"
    );
}

#[test]
fn test_grid_renders_rate_suffix() {
    let mut bd = base_breakdown();
    bd.cache_prefix_tokens = Some(21_900);
    bd.cache_hit_rate = Some(0.75);
    let text = rows_text(bd);
    assert!(
        text.contains("Cache prefix: 21.9k") && text.contains("hit rate 75%"),
        "prefix + rate suffix render together:\n{text}"
    );
}

#[test]
fn test_grid_renders_folded_summary() {
    let mut bd = base_breakdown();
    bd.compact_summary = Some("5 earlier steps (2x)".into());
    let text = rows_text(bd);
    assert!(
        text.contains("Compacted:") && text.contains("5 earlier steps"),
        "compacted summary row renders:\n{text}"
    );
}

/// Negative case: when cache_prefix_tokens + compact_summary are both None
/// (the base fixture, = a pre-compact session with no prior turn), neither
/// row renders. Guards against a regression that draws the rows
/// unconditionally (e.g. "Cache prefix: 0") — the positive tests alone
/// would stay green under that regression.
#[test]
fn test_grid_omits_rows_none() {
    let text = rows_text(base_breakdown());
    assert!(
        !text.contains("Cache prefix"),
        "prefix row should be absent when cache_prefix_tokens is None:\n{text}"
    );
    assert!(
        !text.contains("Compacted:"),
        "compacted row should be absent when compact_summary is None:\n{text}"
    );
}

/// The combination cell: prefix Some + rate None + compact_summary Some
/// (a post-compact session with zero new turns — /context run after a
/// compact but before the next provider call so no cache hit yet). All
/// three rows must render independently: prefix (no rate suffix) + compacted.
/// This is the state-derivation uncovered cell: the three are tested
/// individually above, but the simultaneous combination (prefix has value +
/// rate None + manifest exists) was not — the kind of gap any→same hides.
#[test]
fn test_grid_renders_prefix_folded() {
    let mut bd = base_breakdown();
    bd.cache_prefix_tokens = Some(21_900);
    bd.cache_hit_rate = None;
    bd.compact_summary = Some("5 earlier steps (2x)".into());
    let text = rows_text(bd);
    assert!(
        text.contains("Cache prefix: 21.9k tokens"),
        "prefix renders with compacted present + rate absent:\n{text}"
    );
    assert!(
        !text.contains("hit rate"),
        "no rate suffix when hit_rate is None even with compacted present:\n{text}"
    );
    assert!(
        text.contains("Compacted:") && text.contains("5 earlier steps"),
        "compacted renders with prefix present:\n{text}"
    );
}

/// The model line: "test · 100k / 200k tokens (50%)". The most-seen
/// legend row but never asserted — guards a regression that drops it or
/// misformats the pct.
#[test]
fn test_legend_renders_model_line() {
    let text = rows_text(base_breakdown());
    assert!(
        text.contains("test \u{00b7} 100k / 200k tokens (50%)"),
        "model line missing/misformatted (want model + 50% pct):\n{text}"
    );
}

/// The summary line names the compaction threshold only when it fires below
/// the window, and it names the occupancy source only when estimated.
#[test]
fn test_legend_annotates_source() {
    let mut bd = base_breakdown();
    bd.occupancy_source = Some(OccupancySource::Measured);
    bd.auto_compact_budget_tokens = 320_000;
    let text = rows_text(bd);
    assert!(
        text.contains("test \u{00b7} 100k / 200k tokens (50%)")
            && !text.contains("measured")
            && !text.contains("auto-compact"),
        "measured source stays silent and a budget above the window hides:\n{text}"
    );
    let mut estimated = base_breakdown();
    estimated.occupancy_source = Some(OccupancySource::Estimated);
    estimated.context_window = 1_000_000;
    estimated.auto_compact_budget_tokens = 320_000;
    let suppressed = rows_text(estimated.clone());
    assert!(
        suppressed.contains("test \u{00b7} 100k / 1m tokens (10%) \u{00b7} estimated")
            && !suppressed.contains("auto-compact"),
        "suppressed compaction does not label the ceiling as auto-compact:\n{suppressed}"
    );
    estimated.auto_compact_enabled = true;
    let text = rows_text(estimated);
    assert!(
        text.contains(
            "test \u{00b7} 100k / 1m tokens (10%) \u{00b7} auto-compact at 320k \u{00b7} estimated"
        ),
        "budget headline and estimated source missing:\n{text}"
    );
    let plain = rows_text(base_breakdown());
    assert!(
        !plain.contains("auto-compact"),
        "no budget suffix when compaction reports none:\n{plain}"
    );
}

/// The headline and grid share the model window as their scale, so the
/// percentage matches the status bar gauge while the budget names itself.
#[test]
fn test_grid_scales_to_window() {
    let mut bd = base_breakdown();
    bd.total_tokens = 35_000;
    bd.context_window = 1_000_000;
    bd.auto_compact_budget_tokens = 320_000;
    bd.auto_compact_enabled = true;
    bd.categories[0].tokens = 35_000;
    bd.grid = vec![
        vec![GridCell {
            category_idx: 0,
            fullness: 0.5,
        }];
        2
    ];
    let text = rows_text(bd);
    assert!(
        text.contains("35k / 1m tokens (4%) \u{00b7} auto-compact at 320k"),
        "window headline with budget suffix missing:\n{text}"
    );
    assert!(
        text.contains("3.5%"),
        "category share uses the window:\n{text}"
    );
}

/// The free-space row and category shares normalize to the model window, so
/// the rows sum to 100% and the flat text agrees.
#[test]
fn test_free_space_fills_window() {
    let mut bd = base_breakdown();
    bd.total_tokens = 20_000;
    bd.context_window = 200_000;
    bd.auto_compact_budget_tokens = 100_000;
    bd.auto_compact_enabled = true;
    bd.categories = vec![
        CategoryBreakdown {
            label: "Messages".into(),
            color_hint: 61,
            tokens: 20_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Free space".into(),
            color_hint: 245,
            tokens: 147_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Autocompact buffer".into(),
            color_hint: 244,
            tokens: 33_000,
            is_deferred: false,
            is_reserved: true,
        },
    ];
    let view = ContextView {
        breakdown: Box::new(bd.clone()),
        drill: ContextDrillDown::from_breakdown(&bd),
        suggestions: vec![],
    };
    let rendered = rows_text(bd);
    let flat = context_grid_text(&view);
    assert!(
        rendered.contains("20k / 200k tokens (10%) \u{00b7} auto-compact at 100k"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Messages: 20k tokens (10.0%)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Free space: 147k tokens (73.5%)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Autocompact buffer: 33k tokens (16.5%)"),
        "{rendered}"
    );
    assert!(
        flat.contains("20k / 200k tokens (10%) \u{00b7} auto-compact at 100k"),
        "{flat}"
    );
    assert!(flat.contains("Messages: 20000 tokens (10.0%)"), "{flat}");
    assert!(flat.contains("Free space: 147000 tokens (73.5%)"), "{flat}");
    assert!(
        flat.contains("Autocompact buffer: 33000 tokens (16.5%)"),
        "{flat}"
    );
}

/// Content plus the window-sized reserve still tiles the model window; the
/// legend, the flat text, and the grid agree on the window basis.
#[test]
fn test_window_overflow_rows() {
    let mut bd = base_breakdown();
    bd.total_tokens = 70_000;
    bd.context_window = 200_000;
    bd.auto_compact_budget_tokens = 100_000;
    bd.categories = vec![
        CategoryBreakdown {
            label: "Messages".into(),
            color_hint: 61,
            tokens: 70_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Free space".into(),
            color_hint: 245,
            tokens: 0,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Autocompact buffer".into(),
            color_hint: 244,
            tokens: 33_000,
            is_deferred: false,
            is_reserved: true,
        },
    ];
    let rows = bd.display_categories();
    bd.grid = build_grid(&rows, bd.basis_tokens(), 80, None);
    let rendered = rows_text(bd.clone());
    let flat = context_grid_text(&ContextView {
        breakdown: Box::new(bd.clone()),
        drill: ContextDrillDown::from_breakdown(&bd),
        suggestions: vec![],
    });
    let pct_total: f64 = rows
        .iter()
        .map(|c| 100.0 * f64::from(c.tokens) / 200_000.0)
        .sum();
    assert!(
        (pct_total - 100.0).abs() < 0.2,
        "rows sum to 100: {pct_total}"
    );
    for cat in rows.iter().filter(|c| c.tokens > 0) {
        let line = format!("{}: {} tokens", cat.label, cat.tokens);
        assert!(flat.contains(&line), "flat missing {line}:\n{flat}");
        let pct = format!("({:.1}%)", 100.0 * f64::from(cat.tokens) / 200_000.0);
        assert!(
            rendered.contains(&pct),
            "rendered missing {pct}:\n{rendered}"
        );
        assert!(flat.contains(&pct), "flat missing {pct}:\n{flat}");
    }
    let cells: Vec<&GridCell> = bd.grid.iter().flatten().collect();
    assert_eq!(cells.len(), 100);
    for (idx, cat) in rows.iter().enumerate() {
        if cat.tokens == 0 {
            continue;
        }
        let count = cells.iter().filter(|c| c.category_idx == idx).count();
        let expected = ((f64::from(cat.tokens) / 200_000.0) * 100.0).round() as usize;
        assert!(
            count.abs_diff(expected) <= 1,
            "{}: {count} cells for {expected}",
            cat.label
        );
    }
}

/// A rebuilt grid resolves its cells against the rows the legend draws, so a
/// deferred row ahead of them cannot shift their color or glyph.
#[test]
fn test_rebuilt_grid_skips_deferred() {
    let mut bd = base_breakdown();
    bd.context_window = 200_000;
    bd.auto_compact_budget_tokens = 0;
    bd.total_tokens = 20_000;
    bd.cache_breakpoint = None;
    bd.cache_prefix_tokens = None;
    bd.categories = vec![
        CategoryBreakdown {
            label: "Deferred".into(),
            color_hint: 196,
            tokens: 50_000,
            is_deferred: true,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Messages".into(),
            color_hint: 61,
            tokens: 20_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Free space".into(),
            color_hint: 245,
            tokens: 130_000,
            is_deferred: false,
            is_reserved: false,
        },
    ];
    bd.grid = vec![
        vec![
            GridCell {
                category_idx: 0,
                fullness: 1.0,
            };
            2
        ];
        2
    ];
    let drill = ContextDrillDown::from_breakdown(&bd);
    let view = ContextView {
        breakdown: Box::new(bd),
        drill,
        suggestions: vec![],
    };
    let rows = render_as_rows(&view, usize::MAX);
    let mut balls = 0usize;
    let mut content_color = 0usize;
    for (_, line) in &rows {
        for span in &line.spans {
            if span.content.contains('\u{26C1}') {
                balls += 1;
                if span.style.fg == Some(Color::Indexed(61)) {
                    content_color += 1;
                }
            }
        }
    }
    assert!(balls > 0, "the rebuilt grid draws content cells");
    assert_eq!(balls, content_color, "content cells keep their own color");
}

/// A grid at least as tall as the legend renders as sent instead of being
/// rebuilt from the categories.
#[test]
fn test_supplied_grid_kept() {
    let mut bd = base_breakdown();
    bd.auto_compact_budget_tokens = 320_000;
    bd.categories = vec![CategoryBreakdown {
        label: "Messages".into(),
        color_hint: 61,
        tokens: 35_000,
        is_deferred: false,
        is_reserved: false,
    }];
    bd.grid = vec![
        vec![
            GridCell {
                category_idx: 0,
                fullness: 1.0,
            };
            6
        ];
        10
    ];
    let drill = ContextDrillDown::from_breakdown(&bd);
    let view = ContextView {
        breakdown: Box::new(bd),
        drill,
        suggestions: vec![],
    };
    let rows = render_as_rows(&view, usize::MAX);
    let first_grid_row = &rows[1].0;
    assert_eq!(
        first_grid_row.chars().filter(|c| *c == '\u{26C1}').count(),
        6,
        "the six-column supplied grid is drawn as sent: {first_grid_row}"
    );
}

/// Over-window usage clamps to 100 in the headline like the status gauge.
#[test]
fn test_window_over_clamps() {
    let mut bd = base_breakdown();
    bd.total_tokens = 1_200_000;
    bd.context_window = 1_000_000;
    bd.auto_compact_budget_tokens = 320_000;
    bd.auto_compact_enabled = true;
    let text = rows_text(bd);
    assert!(
        text.contains("1.2m / 1m tokens (100%) \u{00b7} auto-compact at 320k"),
        "{text}"
    );
    assert!(!text.contains("120%"), "{text}");
}

/// A non-free category row: the base fixture has "System prompt" but no
/// test asserted its render — only Free space (at the PTY layer) covered
/// the category-row mechanism. This pins the non-free label + token line.
#[test]
fn test_legend_renders_category_row() {
    let text = rows_text(base_breakdown());
    assert!(
        text.contains("System prompt:"),
        "non-free category label missing:\n{text}"
    );
    assert!(
        text.contains("21.9k tokens"),
        "category token line missing:\n{text}"
    );
}

/// A reserved category row + the reserved grid glyph. Zero coverage today
/// — the reserved branch (grid_row_spans + legend reserved section) was
/// never asserted.
#[test]
fn test_legend_renders_reserved_row() {
    let bd = ContextBreakdown {
        model: "test".into(),
        total_tokens: 100_000,
        context_window: 200_000,
        occupancy_source: None,
        auto_compact_budget_tokens: 0,
        auto_compact_enabled: false,
        categories: vec![CategoryBreakdown {
            label: "Output cap".into(),
            color_hint: 196,
            tokens: 8_000,
            is_deferred: false,
            is_reserved: true,
        }],
        grid: vec![vec![GridCell {
            category_idx: 0,
            fullness: 1.0,
        }]],
        cache_breakpoint: None,
        memory_files: Vec::new(),
        skills: Vec::new(),
        compact_summary: None,
        cache_prefix_tokens: None,
        cache_hit_rate: None,
        tool_footprints: Vec::new(),
        delegated: None,
        cas: None,
    };
    let text = rows_text(bd);
    assert!(
        text.contains("Output cap:") && text.contains("8k tokens"),
        "reserved category row missing:\n{text}"
    );
    assert!(
        text.contains('\u{26DD}'),
        "reserved glyph missing from grid:\n{text}"
    );
}

/// Grid glyph selection by fullness: ≥0.7 → filled ◱, >0 → hollow ◐,
/// 0.0 → empty ▢. The 0.6/0.7 boundary (FULL_GLYPH_THRESHOLD) is where a
/// regression mis-picks. Tests asserted glyph presence before, not which
/// glyph for which fullness.
#[test]
fn test_grid_glyph_picks_fullness() {
    fn bd_fullness(fullness: f32) -> ContextBreakdown {
        let mut bd = base_breakdown();
        bd.grid = vec![vec![GridCell {
            category_idx: 0,
            fullness,
        }]];
        bd
    }
    // fullness 1.0 → filled ball ◱
    assert!(
        rows_text(bd_fullness(1.0)).contains('\u{26C1}'),
        "fullness 1.0 should pick filled ball"
    );
    // boundary 0.7 → filled ball ◱ (≥ threshold)
    assert!(
        rows_text(bd_fullness(0.7)).contains('\u{26C1}'),
        "fullness 0.7 boundary should pick filled ball"
    );
    // fullness 0.6 → hollow ball ◐
    assert!(
        rows_text(bd_fullness(0.6)).contains('\u{26C0}'),
        "fullness 0.6 should pick hollow ball"
    );
    // fullness 0.0 → empty ▢
    assert!(
        rows_text(bd_fullness(0.0)).contains('\u{26F6}'),
        "fullness 0.0 should pick empty glyph"
    );
}

/// The cache breakpoint draws a vertical bar at the cell where the cached
/// prefix ends, so the user can see how much of the grid is the stable
/// cached prefix vs the per-turn fresh suffix. Pins the marker renders at
/// the right flat cell index across a multi-cell grid.
#[test]
fn test_grid_renders_breakpoint_marker() {
    let mut bd = base_breakdown();
    // A 5-cell single-row grid; breakpoint at cell 2 (cells 0,1 cached,
    // cell 2 onward fresh). base_breakdown's one category is idx 0.
    bd.grid = vec![vec![
        GridCell {
            category_idx: 0,
            fullness: 1.0
        };
        5
    ]];
    bd.cache_breakpoint = Some(2);
    let text = rows_text(bd);
    assert!(
        text.contains('\u{2502}'),
        "cache breakpoint bar should render at cell 2:\n{text}"
    );
}

/// A realistic near-capacity breakdown so suggestions_for fires on real-ish
/// data, not just the stub breakdown (Messages=120k) that
/// test_grid_inline_renders_suggestions uses. pct=85 (>= 80), a bash
/// footprint at 18% (>= 15% and >= 10k), memory files at 8% (>= 5% and
/// >= 5k) -- three triggers met.
fn full_context_breakdown() -> ContextBreakdown {
    ContextBreakdown {
        model: "test".into(),
        total_tokens: 85_000,
        context_window: 100_000,
        occupancy_source: None,
        auto_compact_budget_tokens: 0,
        auto_compact_enabled: false,
        categories: vec![
            CategoryBreakdown {
                label: "System prompt".into(),
                color_hint: 244,
                tokens: 2_000,
                is_deferred: false,
                is_reserved: false,
            },
            CategoryBreakdown {
                label: "System tools".into(),
                color_hint: 245,
                tokens: 6_000,
                is_deferred: false,
                is_reserved: false,
            },
            CategoryBreakdown {
                label: "Messages".into(),
                color_hint: 246,
                tokens: 20_000,
                is_deferred: false,
                is_reserved: false,
            },
            CategoryBreakdown {
                label: "Free space".into(),
                color_hint: 247,
                tokens: 15_000,
                is_deferred: false,
                is_reserved: false,
            },
        ],
        grid: vec![vec![GridCell {
            category_idx: 0,
            fullness: 1.0,
        }]],
        cache_breakpoint: None,
        memory_files: vec![WireFileEntry {
            label: "AGENTS.md".into(),
            tokens: 8_000,
        }],
        skills: Vec::new(),
        compact_summary: None,
        cache_prefix_tokens: None,
        cache_hit_rate: None,
        tool_footprints: vec![ToolFootprint {
            tool: "bash".into(),
            calls: 4,
            call_tokens: 1_000,
            result_tokens: 17_000,
        }],
        delegated: None,
        cas: None,
    }
}

/// Suggestions fire and render on real-shaped data rather than only on the
/// stub. The zero-turn PTY journey measures an empty context, which crosses no
/// band, so this covers the data to suggestion to render path.
#[test]
fn test_real_data_renders_suggestions() {
    let bd = full_context_breakdown();
    let suggestions = suggestions_for(&bd);
    assert!(
        !suggestions.is_empty(),
        "suggestions fire on a near-capacity breakdown"
    );
    assert!(
        suggestions.iter().any(|s| s.title.contains("Context is")),
        "pct-full suggestion fires: {:?}",
        suggestions.iter().map(|s| &s.title).collect::<Vec<_>>()
    );
    // The remaining suggestions must describe the measurement they were
    // derived from: the tool footprint, not a category bearing its name.
    assert!(
        suggestions
            .iter()
            .any(|s| s.title.contains("Bash results using")),
        "the bash footprint is reported: {:?}",
        suggestions.iter().map(|s| &s.title).collect::<Vec<_>>()
    );
    assert!(
        suggestions
            .iter()
            .any(|s| s.title.contains("Memory files using")),
        "the memory files are reported: {:?}",
        suggestions.iter().map(|s| &s.title).collect::<Vec<_>>()
    );
    // The suggestion titles land in the rendered rows (suggestions_rows).
    let view = ContextView {
        breakdown: Box::new(bd),
        drill: ContextDrillDown::default(),
        suggestions,
    };
    let text: String = render_as_rows(&view, usize::MAX)
        .iter()
        .map(|(p, _)| p.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Suggestions"),
        "suggestions section header renders:\n{text}"
    );
    assert!(
        text.contains("Context is"),
        "pct-full suggestion title renders in the rows:\n{text}"
    );
}

#[test]
fn test_grid_inline_renders_usage() {
    let app = working_app();
    let buf = render_buffer(&app, 100, 40);
    let text = dump(&buf);
    assert!(text.contains("Context Usage"), "bold header missing");
}

#[test]
fn test_grid_inline_renders_memory() {
    let app = working_app_with_drill();
    let buf = render_buffer(&app, 100, 40);
    let text = dump(&buf);
    assert!(text.contains("Memory files"), "memory files header missing");
    assert!(text.contains("MEMORY.md"), "memory file row missing");
}

#[test]
fn test_grid_inline_renders_skills() {
    let app = working_app_with_drill();
    let buf = render_buffer(&app, 100, 40);
    let text = dump(&buf);
    assert!(text.contains("Skills"), "skills header missing");
    assert!(
        text.contains("Ecosystem — .claude/skills/"),
        "skills group must carry the label and scan path the skills pane shows:\n{text}"
    );
}

/// The delegated rows report the two sides of a delegation: what the returns
/// cost in this session's context, and what the children spent in their own.
#[test]
fn test_grid_renders_delegated_rows() {
    let mut bd = base_breakdown();
    bd.delegated = Some(DelegatedContext {
        returned_tokens: 1_200,
        child_tokens: Some(38_000),
        returns: 2,
    });
    let text = rows_text(bd);
    assert!(text.contains("Agents"), "agents header missing:\n{text}");
    assert!(
        text.contains("/agents"),
        "the header points at the pane that acts on it:\n{text}"
    );
    assert!(
        text.contains("In context: 1.2k tokens (2 completed tasks)"),
        "the return cost and task count render:\n{text}"
    );
    assert!(
        text.contains("Subagent work: 38k tokens"),
        "the child total renders:\n{text}"
    );
}

/// A child that reported no input count leaves its total unknown. The row says
/// so rather than printing a zero the session never measured.
#[test]
fn test_grid_delegated_unknown_usage() {
    let mut bd = base_breakdown();
    bd.delegated = Some(DelegatedContext {
        returned_tokens: 400,
        child_tokens: None,
        returns: 1,
    });
    let text = rows_text(bd);
    assert!(
        text.contains("In context: 400 tokens (1 completed task)"),
        "singular task count renders:\n{text}"
    );
    assert!(
        text.contains("Subagent work: unknown"),
        "an unmeasured child total reads unknown:\n{text}"
    );
    assert!(
        !text.contains("Subagent work: 0"),
        "a zero would claim a measurement the session lacks:\n{text}"
    );
}

#[test]
fn test_grid_inline_renders_suggestions() {
    let app = working_app();
    let buf = render_buffer(&app, 100, 50);
    let text = dump(&buf);
    assert!(text.contains("Suggestions"), "suggestions header missing");
    let set = detect_glyph_set();
    assert!(
        text.contains(&format!("{} ", set.warning_marker()))
            || text.contains(&format!("{} ", set.info_marker())),
        "suggestion glyph missing:\n{text}"
    );
    let has_colored_title = (0..50).any(|y| {
        let colored_cols = (0..100)
            .filter(|x| {
                buf.cell((*x, y)).is_some_and(|c| {
                    matches!(
                        c.style().fg,
                        Some(Color::Rgb(255, 193, 7)) | Some(Color::Rgb(177, 185, 249))
                    )
                })
            })
            .count();
        colored_cols > 5
    });
    assert!(
        has_colored_title,
        "full suggestion title carries severity color, not only its leading glyph"
    );
}

#[test]
fn test_grid_variant_pushed_inline() {
    let app = working_app();
    let has_grid = app
        .sessions
        .current
        .transcript
        .iter()
        .any(|l| matches!(l, TranscriptLine::ContextGrid(_)));
    assert!(has_grid, "transcript missing ContextGrid line");
}

#[test]
fn test_context_block_persists_line() {
    // The grid block must stay visible when new content arrives after it.
    // Push ContextGrid, then a System line, render, and assert both the
    // grid text and the system line are present in the same render.
    let mut app = composition::app();
    app.ui.navigation.screen = Screen::Working;
    app.run_command(SlashCommand::Context);
    app.system_line("done reading files");
    let buf = render_buffer(&app, 100, 50);
    let text = dump(&buf);
    assert!(
        text.contains("Context Usage"),
        "grid header missing after subsequent line"
    );
    assert!(
        text.contains("Estimated usage by category"),
        "legend text missing after subsequent line"
    );
    assert!(
        text.contains("done reading files"),
        "subsequent system line missing from render"
    );
}

#[test]
fn test_block_renders_continuation_glyph() {
    let app = working_app();
    let buf = render_buffer(&app, 100, 40);
    let text = dump(&buf);
    assert!(
        text.contains('\u{23BF}'),
        "continuation glyph missing from header"
    );
}

#[test]
fn test_legend_tight_no_gap() {
    // The grid column must be fixed-width (cells * 2), not spread across
    // the whole row which would leave a gap before the legend. With 10
    // cells per row the grid column is 20 display columns; the legend
    // starts right after the 2-col gap, so the legend header text should
    // appear within the first ~28 display columns.
    let app = working_app();
    let buf = render_buffer(&app, 100, 40);
    let text = dump(&buf);
    let legend_row = text
        .lines()
        .find(|l| l.contains("Estimated usage by category"))
        .expect("legend header row");
    let col = legend_row
        .chars()
        .position(|ch| ch == 'E')
        .expect("Estimated text in legend row");
    // Grid is 20 display cols + 2 gap + 5 indent = 27; legend starts by
    // column 28.
    assert!(
        col < 30,
        "legend starts at col {col}, expected < 30 (tight layout); row: {legend_row}"
    );
}

#[test]
fn test_grid_rows_selectable_plain() {
    // The grid renders as plain transcript rows tagged selectable (not
    // widget placeholders): the row set the selection path reads carries
    // the grid glyphs and legend text as real content.
    let app = working_app();
    let _buf = render_buffer(&app, 100, 50);
    let rows = app.ui.frame.layout.last_all_rows.borrow();
    let joined: String = rows
        .iter()
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rows.iter().all(|(role, _)| role.is_selectable()),
        "no /context row may be a non-selectable widget row"
    );
    assert!(
        joined.contains('\u{26C1}') || joined.contains('\u{26C0}'),
        "grid glyph missing from the selectable row text"
    );
    assert!(
        joined.contains("Estimated usage by category"),
        "legend text missing from the selectable row text"
    );
}

#[test]
fn test_empty_grid_renders_row() {
    let view = ContextView::default();
    let rows = render_as_rows(&view, usize::MAX);
    assert_eq!(rows.len(), 1, "empty grid yields a single no-data row");
    assert!(rows[0].0.contains("no data yet"));
}

#[test]
fn test_grid_text_searches_all() {
    let mut bd = base_breakdown();
    bd.categories.push(CategoryBreakdown {
        label: "Free space".into(),
        color_hint: 245,
        tokens: 50_000,
        is_deferred: false,
        is_reserved: false,
    });
    bd.categories.push(CategoryBreakdown {
        label: "Autocompact buffer".into(),
        color_hint: 244,
        tokens: 10_000,
        is_deferred: false,
        is_reserved: true,
    });
    bd.delegated = Some(DelegatedContext {
        returned_tokens: 800,
        child_tokens: Some(20_000),
        returns: 1,
    });
    let view = ContextView {
        breakdown: Box::new(bd),
        drill: ContextDrillDown::default(),
        suggestions: vec![],
    };
    let text = context_grid_text(&view);
    assert!(text.contains("Free space: 168100 tokens"), "{text}");
    assert!(text.contains("Autocompact buffer: 10000 tokens"), "{text}");
    assert!(text.contains("Agents · /agents: 800 tokens"), "{text}");
}

mod command;

/// The drill-down rows must come from the wire breakdown, not from a default
/// empty drill: the analyzer measures the memory files and skills, so a
/// breakdown that carries them has to render their rows.
#[test]
fn test_drill_reads_the_wire() {
    let mut bd = base_breakdown();
    bd.memory_files = vec![WireFileEntry {
        label: "~/.houyicoder/memory/MEMORY.md".to_string(),
        tokens: 6_600,
    }];
    bd.skills = vec![WireSkillEntry {
        source: "claude_eco".to_string(),
        name: "design-review".to_string(),
        tokens: 360,
        announced: true,
    }];
    let drill = ContextDrillDown::from_breakdown(&bd);
    assert_eq!(drill.memory_files.len(), 1, "memory rows read off the wire");
    assert_eq!(
        drill.memory_files[0].label,
        "~/.houyicoder/memory/MEMORY.md"
    );
    assert_eq!(drill.skills.len(), 1, "skill rows read off the wire");
    assert_eq!(drill.skills[0].source, "claude_eco");

    let text = rows_text(bd);
    assert!(
        text.contains("MEMORY.md") && text.contains("design-review"),
        "the wire rows render in the drill-down: {text}"
    );
}

/// A skill the listing does not announce still shows in the drill-down, marked as the
/// user's to invoke rather than counted: the window carries none of it, so a
/// token figure would report a cost that is not there.
#[test]
fn test_skills_rows_mark_manual() {
    let mut bd = base_breakdown();
    bd.skills = vec![
        WireSkillEntry {
            source: "project".to_string(),
            name: "commit".to_string(),
            tokens: 360,
            announced: true,
        },
        WireSkillEntry {
            source: "claude_eco".to_string(),
            name: "brainstorm".to_string(),
            tokens: 0,
            announced: false,
        },
    ];
    let text = rows_text(bd);
    assert!(
        text.contains("brainstorm: manual"),
        "a skill the listing does not announce reads as the user's to invoke:\n{text}"
    );
    assert!(
        !text.contains("brainstorm: 0 tokens"),
        "a skill the listing does not announce must not report a zero cost as a measurement:\n{text}"
    );
    assert!(
        text.contains("commit: 360 tokens"),
        "an announced skill keeps its token figure:\n{text}"
    );
}

/// The drill-down groups under the /skills pane's own vocabulary: the shared
/// label and scan path, in the shared origin order, whatever order the
/// measurement reported the rows in.
#[test]
fn test_skills_rows_share_order() {
    let mut bd = base_breakdown();
    bd.skills = vec![
        WireSkillEntry {
            source: "claude_eco".to_string(),
            name: "ego".to_string(),
            tokens: 100,
            announced: true,
        },
        WireSkillEntry {
            source: "project".to_string(),
            name: "commit".to_string(),
            tokens: 200,
            announced: true,
        },
    ];
    let text = rows_text(bd);
    let native = text
        .find("Native — .houyicoder/skills/")
        .unwrap_or_else(|| panic!("the project group is unnamed:\n{text}"));
    let eco = text
        .find("Ecosystem — .claude/skills/")
        .unwrap_or_else(|| panic!("the ecosystem group is unnamed:\n{text}"));
    assert!(
        native < eco,
        "the pane's origin order puts Native before Ecosystem:\n{text}"
    );
    assert!(
        !text.contains("claude_eco"),
        "the raw origin key must not reach the reader:\n{text}"
    );
}

/// A suggestion whose detail is wider than the pane keeps its tail: the row
/// wraps under the section's own indent instead of being clipped at the right
/// edge, and no emitted row exceeds the pane width. The detail spans more than
/// two panes so the middle continuation rows are exercised, which is where a
/// wrap that adds the indent after wrapping would overflow.
#[test]
fn test_suggestion_detail_wraps() {
    let detail = "Largest: AGENTS.md (8.5k), Recalled memories (10 entries) (4k), \
                  Memory index (36 entries) (2.3k). Use /memory to review and prune \
                  stale entries. Largest: AGENTS.md (8.5k), Recalled memories (10 \
                  entries) (4k), Memory index (36 entries) (2.3k). Use /memory to \
                  review and prune stale entries. Largest: AGENTS.md (8.5k), \
                  Recalled memories (10 entries) (4k), Memory index (36 entries) \
                  (2.3k). Use /memory to review and prune stale entries.";
    let view = ContextView {
        breakdown: Box::new(stub_breakdown()),
        drill: ContextDrillDown::default(),
        suggestions: vec![ContextSuggestion {
            severity: SuggestionSeverity::Info,
            title: "Memory files using 14.9k tokens (7%)".to_string(),
            detail: detail.to_string(),
            savings_tokens: Some(4_500),
        }],
    };
    let rows = render_as_rows(&view, 80);
    for (plain, _) in &rows {
        assert!(
            UnicodeWidthStr::width(plain.as_str()) <= 80,
            "row wider than the pane: {plain:?}"
        );
    }
    let head = rows
        .iter()
        .position(|(plain, _)| plain.contains("Largest:"))
        .expect("the detail's head is on a row");
    let tail = rows
        .iter()
        .rposition(|(plain, _)| plain.contains("stale entries."))
        .unwrap_or_else(|| panic!("the detail lost its tail: {rows:#?}"));
    assert!(
        tail >= head + 3,
        "the detail needs several rows to exercise a middle continuation: {rows:#?}"
    );
    for (plain, _) in &rows[head..=tail] {
        assert!(
            plain.starts_with("       "),
            "a wrapped continuation must hang under the section indent: {plain:?}"
        );
    }
}

/// The two boundary widths the wrap budgets against: a zero width means the
/// pane size is unknown, so rows go out unwrapped and the terminal clips, while
/// one column still breaks every grapheme onto its own row without overflowing.
#[test]
fn test_context_rows_narrow() {
    let detail = "Largest: AGENTS.md (8.5k), Memory index (36 entries) (2.3k). \
                  Use /memory to review and prune stale entries.";
    let view = ContextView {
        breakdown: Box::new(stub_breakdown()),
        drill: ContextDrillDown::default(),
        suggestions: vec![ContextSuggestion {
            severity: SuggestionSeverity::Info,
            title: "Memory files using 14.9k tokens (7%)".to_string(),
            detail: detail.to_string(),
            savings_tokens: Some(4_500),
        }],
    };
    let unknown = render_as_rows(&view, 0);
    assert!(
        unknown
            .iter()
            .any(|(plain, _)| plain.contains("prune stale entries.")),
        "a zero width leaves the row whole: {unknown:#?}"
    );
    let narrow = render_as_rows(&view, 1);
    for (plain, _) in &narrow {
        assert!(
            UnicodeWidthStr::width(plain.as_str()) <= 1,
            "a one-column pane must not receive a wider row: {plain:?}"
        );
    }
}

/// A session that stored results measures every figure in the account, so
/// the legend names them all on one line.
fn cas_usage() -> CasUsage {
    CasUsage {
        results: Some(3),
        blocks: 4,
        raw_bytes: Some(23_040),
        unmeasured_results: Some(0),
        save_failed: Some(0),
        truncated: Some(0),
        assembly: Some(CasAssemblyUsage {
            assembly_id: 7,
            full: 1,
            preview: 2,
            pointer: 1,
            unavailable: 0,
            unclassified: 0,
            size: 1_200,
            unit: CasSizeUnit::Tokens,
        }),
        model_reads: 2,
        ui_reads: Some(1),
        failed_reads: 0,
        unknown_reads: 0,
        reads_recorded: true,
        tracked: true,
        indexed: Some(CasIndexUsage {
            indexed: 3,
            complete: true,
            corrupt: 0,
            as_of: Some("1900".to_string()),
        }),
    }
}

#[test]
fn test_cas_absent_renders_none() {
    let mut bd = base_breakdown();
    bd.cas = None;
    let text = rows_text(bd);
    assert!(!text.contains("cas:"), "{text}");
    assert!(!text.contains("Saved large outputs"), "{text}");
}

/// A session that stored results summarizes them in uniform token units without
/// repeating a raw cas legend row.
#[test]
fn test_cas_rows_show_summary() {
    let mut bd = base_breakdown();
    let cas = cas_usage();
    bd.cas = Some(cas);
    let text = rows_text(bd);
    assert!(!text.contains("cas:"), "{text}");
    assert!(text.contains("Saved large outputs"), "{text}");
    assert!(
        text.contains(
            "3 large results offloaded (~5.8k tokens raw \u{2192} ~1.2k tokens in context)"
        ),
        "{text}"
    );
}

#[test]
fn test_cas_rows_singular() {
    let mut bd = base_breakdown();
    let mut cas = cas_usage();
    cas.results = Some(1);
    cas.raw_bytes = Some(35_020);
    if let Some(a) = cas.assembly.as_mut() {
        a.unit = CasSizeUnit::Bytes;
        a.size = 492;
    }
    bd.cas = Some(cas);
    let text = rows_text(bd);
    assert!(
        text.contains(
            "1 large result offloaded (~8.8k tokens raw \u{2192} ~123 tokens in context)"
        ),
        "{text}"
    );
    let mut zero_bd = base_breakdown();
    let mut zero_cas = cas_usage();
    zero_cas.results = Some(0);
    zero_cas.blocks = 0;
    zero_cas.raw_bytes = Some(0);
    zero_bd.cas = Some(zero_cas);
    assert!(!rows_text(zero_bd).contains("Saved large outputs"));
    let mut no_raw_bd = base_breakdown();
    let mut no_raw_cas = cas_usage();
    no_raw_cas.results = None;
    no_raw_cas.blocks = 4;
    no_raw_cas.raw_bytes = None;
    no_raw_bd.cas = Some(no_raw_cas);
    assert!(rows_text(no_raw_bd).contains("4 large results offloaded (~1.2k tokens in context)"));
}

/// Every block-store row hangs inside the pane at a forty-column terminal, so
/// the account cannot spill past the edge of a narrow window.
#[test]
fn test_cas_rows_wrap_narrow() {
    let mut bd = base_breakdown();
    bd.cas = Some(cas_usage());
    let drill = ContextDrillDown::from_breakdown(&bd);
    let view = ContextView {
        breakdown: Box::new(bd),
        drill,
        suggestions: vec![],
    };
    let rows = render_as_rows(&view, 40);
    let storage_start = rows
        .iter()
        .position(|(plain, _)| plain.contains("Saved large outputs"))
        .expect("the account renders");
    for (plain, _) in &rows[storage_start..] {
        assert!(
            UnicodeWidthStr::width(plain.as_str()) <= 40,
            "a 40-column pane must not receive a wider row: {plain:?}"
        );
    }
}

#[test]
fn test_grid_expands_to_legend() {
    let mut bd = stub_breakdown();
    bd.grid.truncate(2);
    bd.cache_prefix_tokens = Some(20_000);
    let text = rows_text(bd);
    assert!(
        text.contains('\u{2502}') && text.contains('\u{26F6}'),
        "expanded grid keeps breakpoint and free space:\n{text}"
    );
}
