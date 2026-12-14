use super::*;
use crate::markdown::render_agent_text;
use crate::records::ToolOutcome;
use crate::selection::{TAG_DIFF_ADD, TAG_DIFF_CTX, TAG_DIFF_DEL, TAG_DIFF_SECTION};
use crate::view::markers::result_body_rows;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;

/// Synthetic fill and promotion helpers for the capacity test.
impl RenderCache {
    fn previous_count(&self) -> usize {
        self.previous.len()
    }

    fn forced_key(seed: u64) -> Key {
        Key {
            kind: 200,
            h1: seed,
            h2: seed.wrapping_mul(31),
            width: 80,
            expanded: false,
        }
    }

    fn insert_forced(&mut self, seed: u64) {
        self.map.insert(
            Self::forced_key(seed),
            CachedRender::Agent {
                lines: Vec::new(),
                plain: Vec::new(),
            },
        );
    }

    fn promote_key(&mut self, seed: u64) {
        self.get(&Self::forced_key(seed));
    }
}

/// The cache is transparent: a cached agent render matches the direct
/// render, and the count path (no clone) agrees with the render path.
#[test]
fn test_agent_cache_round_trips() {
    let text = "one two three four five six seven eight nine ten";
    let width = 12;
    let mut cache = RenderCache::default();
    let (cached_lines, cached_plain) = cache.agent_rows(text, width);
    let marker = detect_glyph_set().assistant_marker();
    let (direct_lines, direct_plain) = render_agent_text(marker, text, width as usize);
    assert_eq!(cached_lines.len(), direct_lines.len());
    assert_eq!(cached_plain, direct_plain);
    assert_eq!(cache.agent_row_count(text, width), cached_lines.len());
    // A repeat hit returns the same rows (the memoization contract).
    let again = cache.agent_rows(text, width);
    assert_eq!(again.1, cached_plain);
}

/// Width is part of the key: a long line wraps to more rows at a narrow
/// width than a wide one, so the two cache entries must not collide.
#[test]
fn test_cache_keys_on_width() {
    let text = "alpha bravo charlie delta echo foxtrot golf hotel";
    let mut cache = RenderCache::default();
    let narrow = cache.agent_row_count(text, 8);
    let wide = cache.agent_row_count(text, 80);
    assert!(narrow > wide, "{narrow} should exceed {wide}");
}

/// The tool cache is transparent too: cached rows match the direct plan,
/// and the count path agrees with the render path. Count and render pass
/// the same call_id + outcome so they share one entry.
#[test]
fn test_tool_cache_round_trips() {
    let body = "@@ -1,2 +1,2 @@\n context\n-old line\n+new line\n";
    let mut cache = RenderCache::default();
    let cached = cache.tool_rows(body, "call_1", None, false, true, 80);
    let direct = result_body_rows(body, "call_1", None, false, true, 80);
    assert_eq!(cached.len(), direct.len());
    assert_eq!(
        cache.tool_row_count(body, "call_1", None, false, true, 80),
        cached.len()
    );
}

/// The outcome is part of the tool cache key: the same body and call id that
/// ended refused and the one that never ran are two different renderings, so
/// a shared entry would show the first verdict under the second call's state.
#[test]
fn test_tool_cache_keys_outcome() {
    let body = "command output";
    let mut cache = RenderCache::default();
    let blocked = cache.tool_rows(body, "call_1", Some(ToolOutcome::Blocked), false, false, 80);
    let refused = cache.tool_rows(body, "call_1", Some(ToolOutcome::Refused), false, false, 80);
    let not_run = cache.tool_rows(body, "call_1", Some(ToolOutcome::NotRun), false, false, 80);
    assert_eq!(
        blocked.first().and_then(|row| row.2),
        Some(ToolOutcome::Blocked)
    );
    assert_eq!(
        refused.first().and_then(|row| row.2),
        Some(ToolOutcome::Refused)
    );
    assert_eq!(
        not_run.first().and_then(|row| row.2),
        Some(ToolOutcome::NotRun),
        "a refused entry does not answer for a call that never ran"
    );
}

/// Memoization contract: a repeat render at the same width is a hit and
/// does not store a new entry — the property that kills the scroll freeze
/// (a 4000-line transcript re-renders from the cache, not by re-parsing).
#[test]
fn test_repeat_render_hits_cache() {
    let text = "the quick brown fox jumps over the lazy dog";
    let mut cache = RenderCache::default();
    cache.agent_rows(text, 30);
    let after_first = cache.entry_count();
    cache.agent_rows(text, 30);
    assert_eq!(cache.entry_count(), after_first);
    cache.agent_row_count(text, 30);
    assert_eq!(cache.entry_count(), after_first);
    // A distinct line adds exactly one entry; same line does not.
    cache.agent_rows("distinct content", 30);
    assert_eq!(cache.entry_count(), after_first + 1);
}

/// The live-streaming caches are single-slot, not LRU: streaming text that
/// grows every delta must NOT accumulate one dead full-content entry per
/// delta into the LRU map (which would trip the wholesale clear + reintroduce
/// the scroll freeze). Hundreds of deltas → at most 2 live slots (one agent,
/// one reason), and the LRU map stays empty.
#[test]
fn test_live_text_no_pollution() {
    let mut cache = RenderCache::default();
    // Simulate a few hundred streaming deltas (growing text).
    let base = "reasoning step by step ";
    for i in 0..200 {
        let mut s = base.repeat(i % 10 + 1);
        s.push_str(&i.to_string());
        cache.live_agent_rows(&s, 60);
        cache.live_reason_rows(&s, 60);
        cache.live_agent_row_count(&s, 60);
        cache.live_reason_row_count(&s, 60);
    }
    assert_eq!(
        cache.entry_count(),
        0,
        "streaming text must not insert into the LRU map"
    );
    assert!(
        cache.live_slot_count() <= 2,
        "at most 2 live slots (agent + reason), got {}",
        cache.live_slot_count()
    );
    // A repeat of the last content is a slot hit (no recompute — the slot
    // holds it).
    let last = format!("{}{}", base.repeat(10), 199);
    let a = cache.live_reason_rows(&last, 60);
    let b = cache.live_reason_rows(&last, 60);
    assert_eq!(a, b);
}

/// A generation roll moves the current map to the previous one; a lookup that
/// only the previous map holds is promoted back into the current map, so an
/// entry reused after a roll survives instead of dropping with the old
/// generation. A whole-map clear would lose it.
#[test]
fn test_generation_promotes_hot_entry() {
    let mut cache = RenderCache::default();
    let key = Key {
        kind: 0,
        h1: 1,
        h2: 2,
        width: 10,
        expanded: false,
    };
    cache.map.insert(
        key.clone(),
        CachedRender::Plain {
            rows: vec!["kept".into()],
        },
    );
    // Roll: the populated current map becomes the previous generation.
    cache.evict_if_needed_forced();
    assert!(cache.map.is_empty(), "the roll emptied the current map");
    assert!(
        cache.previous.contains_key(&key),
        "the entry moved to the previous generation"
    );

    // A lookup finds it in the previous map and promotes it back.
    let hit = cache.get(&key).map(|c| c.len());
    assert_eq!(hit, Some(1), "the previous-generation entry is a hit");
    assert!(
        cache.map.contains_key(&key),
        "the hit was promoted into the current map"
    );
    assert!(
        cache.previous.is_empty(),
        "promotion removed it from the previous map"
    );
}

/// The deferred diff line is identical to direct colouring: for every diff row
/// of a block, the line diff_line returns equals the line diff_rows produces
/// for that row, block grammar state and all. Caching the colour must not
/// change a single span.
#[test]
fn test_lazy_diff_matches_direct() {
    let body = "edit a.rs\n@@ -1,4 +1,4 @@\n fn f() {\n-    old();\n+    new();\n }";
    let call_id = "c9";
    let outcome = Some(ToolOutcome::Success);
    let expanded = true;
    let is_diff = true;
    let width = 50;
    let mut cache = RenderCache::default();
    let rows = cache.tool_rows(body, call_id, outcome, expanded, is_diff, width);
    let key = ToolCacheKey::new(body, call_id, outcome, expanded, is_diff, width);
    let lang = Some("a.rs");

    let diff_input: Vec<_> = rows
        .iter()
        .filter(|(tag, ..)| {
            matches!(
                *tag,
                TAG_DIFF_ADD | TAG_DIFF_DEL | TAG_DIFF_SECTION | TAG_DIFF_CTX
            )
        })
        .map(|(tag, text, _, _, word)| (*tag, text.clone(), word.clone()))
        .collect();
    let direct = diff_rows(&diff_input, width, lang);
    assert!(direct.len() > 1, "the block has multiple diff rows");

    for (idx, want) in direct.iter().enumerate() {
        let got = cache.diff_line(key, lang, idx as u32);
        assert_eq!(
            got.as_ref(),
            Some(want),
            "deferred diff line {idx} equals the directly coloured line"
        );
    }
}

/// Promoting a previous-generation entry while the current map is full must
/// roll the map first, so promotion cannot push the current map past its cap.
#[test]
fn test_promotion_respects_capacity() {
    let mut cache = RenderCache::default();
    let cap = CAP;

    // First generation: fill to the cap and roll it into the previous map.
    for seed in 0..cap as u64 {
        cache.insert_forced(seed);
    }
    cache.evict_if_needed_forced();
    assert_eq!(cache.previous_count(), cap);
    assert_eq!(cache.entry_count(), 0);

    // Second generation: fill the fresh current map back to the cap, so a
    // promotion would push it to one past the cap were the map not rolled
    // first.
    for seed in (cap as u64)..(2 * cap as u64) {
        cache.insert_forced(seed);
    }
    assert_eq!(cache.entry_count(), cap);

    // Promote an entry from the previous map while the current map is full.
    // The evict check rolls the full map into the previous generation and
    // starts a fresh current map, so the promoted entry lands at length one.
    cache.promote_key(0);
    assert_eq!(
        cache.entry_count(),
        1,
        "a promotion at the cap rolls the map instead of overflowing it"
    );
    assert_eq!(
        cache.previous_count(),
        cap,
        "the rolled current map becomes the new previous generation"
    );

    // Below the cap, a promotion moves the entry without rolling: the current
    // map grows by one and the previous map shrinks by one.
    cache.promote_key(cap as u64);
    assert_eq!(cache.entry_count(), 2);
    assert_eq!(cache.previous_count(), cap - 1);
}
