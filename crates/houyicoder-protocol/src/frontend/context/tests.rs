//! Tests for this module.

use super::*;

fn fixture() -> ContextBreakdown {
    let categories = vec![
        CategoryBreakdown {
            label: "system".into(),
            color_hint: 0,
            tokens: 1200,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "user".into(),
            color_hint: 1,
            tokens: 8400,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "tools".into(),
            color_hint: 2,
            tokens: 2400,
            is_deferred: false,
            is_reserved: true,
        },
        CategoryBreakdown {
            label: "free space".into(),
            color_hint: 3,
            tokens: 0,
            is_deferred: false,
            is_reserved: false,
        },
    ];
    let grid = vec![
        vec![
            GridCell {
                category_idx: 0,
                fullness: 1.0,
            },
            GridCell {
                category_idx: 1,
                fullness: 1.0,
            },
            GridCell {
                category_idx: 1,
                fullness: 0.4,
            },
        ],
        vec![
            GridCell {
                category_idx: 2,
                fullness: 1.0,
            },
            GridCell {
                category_idx: 3,
                fullness: 1.0,
            },
            GridCell {
                category_idx: 3,
                fullness: 1.0,
            },
        ],
    ];
    ContextBreakdown {
        model: "test-model".into(),
        total_tokens: 12000,
        context_window: 200000,
        occupancy_source: None,
        auto_compact_budget_tokens: 0,
        auto_compact_enabled: false,
        categories,
        grid,
        cache_breakpoint: Some(2),
        memory_files: Vec::new(),
        skills: Vec::new(),
        compact_summary: None,
        cache_prefix_tokens: None,
        cache_hit_rate: None,
        tool_footprints: vec![
            ToolFootprint {
                tool: "read".into(),
                calls: 3,
                call_tokens: 60,
                result_tokens: 40_000,
            },
            ToolFootprint {
                tool: "bash".into(),
                calls: 2,
                call_tokens: 40,
                result_tokens: 11_000,
            },
        ],
        delegated: Some(DelegatedContext {
            returned_tokens: 1_200,
            child_tokens: Some(38_000),
            returns: 2,
        }),
        cas: None,
    }
}

#[test]
fn test_context_breakdown_round_trips() {
    let original = fixture();
    let json = serde_json::to_string(&original).expect("serialize");
    let back: ContextBreakdown = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, original);
}

/// A breakdown from a server that predates occupancy fields still decodes:
/// the source is absent and the automatic compaction budget reads zero.
#[test]
fn test_occupancy_fields_backward_compatible() {
    let mut payload = serde_json::to_value(fixture()).expect("serialize");
    let object = payload.as_object_mut().expect("breakdown object");
    for key in [
        "occupancySource",
        "autoCompactBudgetTokens",
        "autoCompactEnabled",
    ] {
        object.remove(key);
    }
    let legacy: ContextBreakdown = serde_json::from_value(payload).expect("deserialize");
    assert_eq!(legacy.occupancy_source, None);
    assert_eq!(legacy.auto_compact_budget_tokens, 0);
    assert!(!legacy.auto_compact_enabled);
}

#[test]
fn test_breakdown_uses_camel_case() {
    let json = serde_json::to_string(&fixture()).expect("serialize");
    assert!(
        json.contains("\"totalTokens\""),
        "camelCase key expected: {json}"
    );
    assert!(
        json.contains("\"contextWindow\""),
        "camelCase key expected: {json}"
    );
    assert!(
        json.contains("\"colorHint\""),
        "camelCase key expected: {json}"
    );
    assert!(
        json.contains("\"categoryIdx\""),
        "camelCase key expected: {json}"
    );
    assert!(
        json.contains("\"cacheBreakpoint\""),
        "camelCase key expected: {json}"
    );
    // snake_case must not leak.
    assert!(!json.contains("total_tokens"), "snake_case leaked: {json}");
}

#[test]
fn test_cache_breakpoint_round_trips() {
    let mut bd = fixture();
    bd.cache_breakpoint = None;
    let json = serde_json::to_string(&bd).expect("serialize");
    let back: ContextBreakdown = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, bd);
    assert!(json.contains("null"));
}

/// A skill row read from a payload written before the announced flag existed
/// describes an announced skill: only the announced listing had rows then, so
/// the field's absence is not a skill the listing does not announce.
#[test]
fn test_skill_row_defaults_announced() {
    let json = r#"{"source":"project","name":"commit","tokens":360}"#;
    let row: ContextSkillEntry = serde_json::from_str(json).expect("deserialize");
    assert!(
        row.announced,
        "a row without the field came from the announced listing"
    );

    let unannounced = ContextSkillEntry {
        source: "claude_eco".into(),
        name: "brainstorm".into(),
        tokens: 0,
        announced: false,
    };
    let round_tripped: ContextSkillEntry =
        serde_json::from_str(&serde_json::to_string(&unannounced).expect("serialize"))
            .expect("deserialize");
    assert_eq!(round_tripped, unannounced);
}

/// The preview breakdown must carry everything the view needs to draw: a
/// category per section plus free space, a filled grid, and no cache
/// breakpoint, which only the live measurement knows.
#[test]
fn test_stub_breakdown_renders_grid() {
    let b = stub_breakdown();
    assert!(!b.categories.is_empty());
    assert!(!b.grid.is_empty(), "the preview must produce a grid");
    assert_eq!(b.context_window, 200_000);
    assert!(
        b.cache_breakpoint.is_none(),
        "the preview has no measured breakpoint"
    );
}

/// The model window is the scale basis while it is reported, even when the
/// compaction budget is lower; claimed tokens past the basis still shrink
/// proportionally, and a breakdown with no window falls back to the budget.
#[test]
fn test_display_categories_fit_basis() {
    let bd = ContextBreakdown {
        total_tokens: 70_000,
        context_window: 200_000,
        auto_compact_budget_tokens: 100_000,
        categories: vec![
            CategoryBreakdown {
                label: "System prompt".into(),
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
        ],
        ..Default::default()
    };
    assert_eq!(bd.basis_tokens(), 200_000, "the window is the basis");
    let rows = bd.display_categories();
    let total: u32 = rows.iter().map(|c| c.tokens).sum();
    assert_eq!(total, 200_000, "rows tile the window: {rows:?}");
    let free = rows
        .iter()
        .find(|c| c.label == "Free space")
        .expect("free row");
    assert_eq!(free.tokens, 97_000);
    let content = rows
        .iter()
        .find(|c| c.label == "System prompt")
        .expect("content row");
    let reserved = rows.iter().find(|c| c.is_reserved).expect("reserved row");
    assert!(
        content.tokens > reserved.tokens && reserved.tokens > 0,
        "shares keep their relative size: {rows:?}"
    );
    assert_eq!(bd.used_percent(), 35);

    let no_free = ContextBreakdown {
        auto_compact_budget_tokens: 100_000,
        categories: vec![CategoryBreakdown {
            label: "Messages".into(),
            color_hint: 61,
            tokens: 250_000,
            is_deferred: false,
            is_reserved: false,
        }],
        ..Default::default()
    };
    assert_eq!(
        no_free.basis_tokens(),
        100_000,
        "without a window the budget is the fallback basis"
    );
    let scaled = no_free.display_categories();
    assert_eq!(
        scaled[0].tokens, 100_000,
        "overflow scales without free row"
    );
}

/// Verify that reserved categories (such as Autocompact buffer) are actually
/// allocated cells in the real build_grid implementation.
#[test]
fn test_build_grid_reserved() {
    let categories = vec![
        CategoryBreakdown {
            label: "Messages".into(),
            color_hint: 61,
            tokens: 50_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Free space".into(),
            color_hint: 245,
            tokens: 40_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Autocompact buffer".into(),
            color_hint: 244,
            tokens: 10_000,
            is_deferred: false,
            is_reserved: true,
        },
    ];
    let grid = build_grid(&categories, 100_000, 100, None);
    let total_cells: usize = grid.iter().map(|r| r.len()).sum();
    assert_eq!(total_cells, 100);
    // Find category index of Autocompact buffer
    let reserved_idx = categories
        .iter()
        .position(|c| c.label == "Autocompact buffer")
        .unwrap();
    let reserved_cells: usize = grid
        .iter()
        .flat_map(|r| r.iter())
        .filter(|c| c.category_idx == reserved_idx)
        .count();
    assert_eq!(
        reserved_cells, 10,
        "10k out of 100k must allocate exactly 10 reserved cells"
    );
}
