//! Per-line render cache for the transcript's two expensive parses: the
//! agent-markdown render (markdown::render_agent_text) and the diff/stdout
//! plan (markers::result_body_rows). A 4000-line transcript re-parses every
//! line on each draw, which is the dominant per-frame cost and the scroll
//! freeze root cause.
//!
//! The transcript is rebuilt wholesale on each event batch
//! (turn_driver::rebuild_transcript), so line indices are unstable and the
//! cache cannot key on position. It keys on a 128-bit content hash + pane
//! width + expand flag, which is stable across rebuilds AND across the future
//! disk-backed search load (lines arrive by content, not in-memory index).
//! Two independent 64-bit hashes (different seeds) make a collision need both
//! to collide (~2^-128) — safe as an exact key without storing the source.
//!
//! Both row counting and transcript rendering use this cache, so a line is
//! parsed at most once per (content, width, expand) and reused across all
//! frames and across transcript rebuilds. The count path reads the cached
//! length without cloning; the render path clones the cached rows.

#[cfg(test)]
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::mem;

use ratatui::text::Line;

use crate::markdown::render_agent_text;
use crate::records::ToolOutcome;
use crate::selection::{TAG_DIFF_ADD, TAG_DIFF_CTX, TAG_DIFF_DEL, TAG_DIFF_SECTION};
use crate::ui::rows::row_set::PreRendered;
use crate::view::line_wrap::wrap_indented_block;
use crate::view::line_wrap::wrap_plain_block;
use crate::view::markers::PlannedRow;
use crate::view::markers::diff_rows;
use crate::view::markers::result_body_rows;
use houyicoder_platform::desktop::glyphs::detect_glyph_set;
use std::collections::hash_map::DefaultHasher;

/// Cap on the current generation of cached entries. A steady transcript stays
/// under this (the viewable window caps at a few thousand lines), so a roll is
/// rare and happens on width churn or a large search corpus. Eviction keeps two
/// generations rather than clearing wholesale: on a roll the current map becomes
/// the previous one and a lookup that hits it promotes the entry back, so a hot
/// entry survives the roll instead of being wiped with the whole map.
const CAP: usize = 8192;

enum CachedRender {
    Agent {
        lines: Vec<Line<'static>>,
        plain: Vec<String>,
    },
    Tool {
        rows: Vec<PlannedRow>,
        /// Coloured diff lines for the block, filled on first request from a
        /// render pass that reaches a diff row. None until asked for; the count
        /// path never fills it, so counting a diff block never runs the
        /// highlighter. The first element is the language the lines were
        /// coloured for, so a request for a different language recolours.
        styled_diff: Option<(Option<String>, Vec<Line<'static>>)>,
    },
    Plain {
        rows: Vec<String>,
    },
}

/// A single-slot (not LRU) cached render for the LIVE streaming text — the
/// live assistant reply + the live reasoning preview. These grow every delta,
/// so a content-hash LRU would never hit (each delta is a new key), accumulate
/// one dead full-content entry per delta, and trip the wholesale map.clear —
/// reintroducing the scroll freeze the cache exists to prevent. A single slot
/// that is REPLACED on a miss (not inserted into the LRU) holds at most one
/// entry per kind: the current streaming text. Durable transcript lines stay on
/// the LRU (their content is stable, so it hits).
struct LiveEntry {
    h1: u64,
    h2: u64,
    width: u16,
    render: LiveRender,
}

enum LiveRender {
    Agent {
        lines: Vec<Line<'static>>,
        plain: Vec<String>,
    },
    Plain {
        rows: Vec<String>,
    },
}

impl CachedRender {
    fn len(&self) -> usize {
        match self {
            CachedRender::Agent { lines, .. } => lines.len(),
            CachedRender::Tool { rows, .. } => rows.len(),
            CachedRender::Plain { rows } => rows.len(),
        }
    }
}

#[derive(Hash, Eq, PartialEq, Clone)]
struct Key {
    kind: u8,
    h1: u64,
    h2: u64,
    width: u16,
    expanded: bool,
}

fn hash128(text: &str) -> (u64, u64) {
    let mut s = DefaultHasher::new();
    (0xA5_u8, text).hash(&mut s);
    let h1 = s.finish();
    s = DefaultHasher::new();
    (0x9E_u8, text).hash(&mut s);
    let h2 = s.finish();
    (h1, h2)
}

fn outcome_byte(o: Option<ToolOutcome>) -> u8 {
    match o {
        None => 0,
        Some(ToolOutcome::Running) => 1,
        Some(ToolOutcome::Success) => 2,
        Some(ToolOutcome::Error) => 3,
        Some(ToolOutcome::Refused) => 4,
        Some(ToolOutcome::NotRun) => 5,
        Some(ToolOutcome::Blocked) => 6,
    }
}

fn hash128_tool(
    body: &str,
    call_id: &str,
    outcome: Option<ToolOutcome>,
    is_diff: bool,
) -> (u64, u64) {
    let mut s = DefaultHasher::new();
    (0xA5_u8, body, call_id, outcome_byte(outcome), is_diff).hash(&mut s);
    let h1 = s.finish();
    s = DefaultHasher::new();
    (0x9E_u8, body, call_id, outcome_byte(outcome), is_diff).hash(&mut s);
    let h2 = s.finish();
    (h1, h2)
}

/// The identity of a cached tool-result block, enough to name it from a row
/// without re-hashing the body: the 128-bit content hash over (body, call_id,
/// outcome, is_diff), the wrap width, and the expand flag. A row that defers
/// its diff highlight carries this key plus the diff row index, so the render
/// pass resolves the coloured line from the block the row belongs to.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct ToolCacheKey {
    h1: u64,
    h2: u64,
    width: u16,
    expanded: bool,
}

impl ToolCacheKey {
    /// Build the key a tool block is cached under. Both the count path and the
    /// row that defers its highlight call this, so they name the same entry.
    pub(crate) fn new(
        body: &str,
        call_id: &str,
        outcome: Option<ToolOutcome>,
        expanded: bool,
        is_diff: bool,
        width: u16,
    ) -> Self {
        let (h1, h2) = hash128_tool(body, call_id, outcome, is_diff);
        ToolCacheKey {
            h1,
            h2,
            width,
            expanded,
        }
    }

    fn to_key(self) -> Key {
        Key {
            kind: 1,
            h1: self.h1,
            h2: self.h2,
            width: self.width,
            expanded: self.expanded,
        }
    }
}

/// Resolve a row's styled line through the cache. A ready line is cloned; a
/// deferred diff row colours its whole block on first reach (cached after, so
/// later rows and frames reuse it) and returns its one line. A row with no
/// styled line returns None and the caller styles it by tag.
pub(crate) fn resolve_pre(
    lines: &RefCell<RenderCache>,
    pre: &PreRendered,
) -> Option<Line<'static>> {
    match pre {
        PreRendered::Ready(line) => Some(line.clone()),
        PreRendered::Diff { key, lang, index } => {
            lines.borrow_mut().diff_line(*key, lang.as_deref(), *index)
        }
        PreRendered::None => None,
    }
}

#[derive(Default)]
pub struct RenderCache {
    map: HashMap<Key, CachedRender>,
    /// The previous generation. On a reach of CAP the current map becomes this
    /// one and its entries serve hits until they are looked up or the next roll
    /// replaces them; a hit here is promoted back into the current map so the
    /// hot entries survive across rolls. Empty until the first roll.
    previous: HashMap<Key, CachedRender>,
    /// Single-slot live-streaming caches (not the LRU). See LiveEntry.
    live_agent: Option<LiveEntry>,
    live_reason: Option<LiveEntry>,
    /// Test-only count of block colouring runs on this cache instance, so a
    /// test proves a viewport colours only its visible blocks without a
    /// process-global counter other tests could move.
    #[cfg(test)]
    diff_colour_runs: Cell<usize>,
}

/// Look a key up in the current map first, then the previous generation; a hit
/// in the previous map is moved up to the current one and returned, so the
/// generation shift keeps the entries the next draw actually reuses.
impl RenderCache {
    fn get(&mut self, key: &Key) -> Option<&CachedRender> {
        if let Some(entry) = self.previous.remove(key) {
            // A promoted entry adds to the current map; evict first so the map
            // never grows past its cap when many previous-generation entries
            // are reached in a row. Without this the current and previous
            // generations could reach several times the cap across rolls.
            self.evict_if_needed();
            self.map.insert(key.clone(), entry);
            return self.map.get(key);
        }
        self.map.get(key)
    }
}

impl RenderCache {
    /// Styled + plain agent rows for the render path (clones the cached rows).
    pub fn agent_rows(&mut self, text: &str, width: u16) -> (Vec<Line<'static>>, Vec<String>) {
        let (h1, h2) = hash128(text);
        let key = Key {
            kind: 0,
            h1,
            h2,
            width,
            expanded: false,
        };
        if let Some(CachedRender::Agent { lines, plain }) = self.get(&key) {
            return (lines.clone(), plain.clone());
        }
        self.evict_if_needed();
        let (lines, plain) =
            render_agent_text(detect_glyph_set().assistant_marker(), text, width as usize);
        self.map.insert(
            key,
            CachedRender::Agent {
                lines: lines.clone(),
                plain: plain.clone(),
            },
        );
        (lines, plain)
    }

    /// Agent row count for the count path (no clone — reads the cached length).
    pub fn agent_row_count(&mut self, text: &str, width: u16) -> usize {
        let (h1, h2) = hash128(text);
        let key = Key {
            kind: 0,
            h1,
            h2,
            width,
            expanded: false,
        };
        if let Some(c) = self.get(&key) {
            return c.len();
        }
        self.evict_if_needed();
        let (lines, plain) =
            render_agent_text(detect_glyph_set().assistant_marker(), text, width as usize);
        let n = lines.len();
        self.map.insert(key, CachedRender::Agent { lines, plain });
        n
    }

    /// Planned result rows for the render path (clones the cached rows).
    pub fn tool_rows(
        &mut self,
        body: &str,
        call_id: &str,
        outcome: Option<ToolOutcome>,
        expanded: bool,
        is_diff: bool,
        width: u16,
    ) -> Vec<PlannedRow> {
        let (h1, h2) = hash128_tool(body, call_id, outcome, is_diff);
        let key = Key {
            kind: 1,
            h1,
            h2,
            width,
            expanded,
        };
        if let Some(CachedRender::Tool { rows, .. }) = self.get(&key) {
            return rows.clone();
        }
        self.evict_if_needed();
        let rows = result_body_rows(body, call_id, outcome, expanded, is_diff, width);
        self.map.insert(
            key,
            CachedRender::Tool {
                rows: rows.clone(),
                styled_diff: None,
            },
        );
        rows
    }

    /// Planned result row count for the count path (no clone). Pass the real
    /// call_id and outcome so the count path and render path share one cache
    /// entry per result and apply the same outcome-specific collapse limit.
    pub fn tool_row_count(
        &mut self,
        body: &str,
        call_id: &str,
        outcome: Option<ToolOutcome>,
        expanded: bool,
        is_diff: bool,
        width: u16,
    ) -> usize {
        let (h1, h2) = hash128_tool(body, call_id, outcome, is_diff);
        let key = Key {
            kind: 1,
            h1,
            h2,
            width,
            expanded,
        };
        if let Some(c) = self.get(&key) {
            return c.len();
        }
        self.evict_if_needed();
        let rows = result_body_rows(body, call_id, outcome, expanded, is_diff, width);
        let n = rows.len();
        self.map.insert(
            key,
            CachedRender::Tool {
                rows,
                styled_diff: None,
            },
        );
        n
    }

    /// The coloured line for one diff row of a cached tool block, filled on
    /// first request. index counts only the diff rows of the block, in order,
    /// so it matches the handle the row was built with. The whole block is
    /// coloured in one call so a grammar state opened on one row carries to the
    /// rows after it. A request for a different language recolours. Returns None
    /// when the block is not cached or the index is out of range.
    pub(crate) fn diff_line(
        &mut self,
        key: ToolCacheKey,
        lang: Option<&str>,
        index: u32,
    ) -> Option<Line<'static>> {
        let needs_colour = match self.get(&key.to_key()) {
            Some(CachedRender::Tool { styled_diff, .. }) => styled_diff
                .as_ref()
                .is_none_or(|(cached, _)| cached.as_deref() != lang),
            _ => return None,
        };
        if needs_colour {
            #[cfg(test)]
            self.diff_colour_runs.set(self.diff_colour_runs.get() + 1);
            let CachedRender::Tool { rows, styled_diff } = self.map.get_mut(&key.to_key())? else {
                return None;
            };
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
            *styled_diff = Some((
                lang.map(str::to_string),
                diff_rows(&diff_input, key.width, lang),
            ));
        }
        match self.map.get(&key.to_key()) {
            Some(CachedRender::Tool {
                styled_diff: Some((_, lines)),
                ..
            }) => lines.get(index as usize).cloned(),
            _ => None,
        }
    }

    fn evict_if_needed(&mut self) {
        if self.map.len() >= CAP {
            self.advance_generation();
        }
    }

    /// Roll the two generations: the current map becomes the previous one. A
    /// lookup that hits the previous map promotes the entry back into the
    /// current map, so reused entries survive the roll.
    fn advance_generation(&mut self) {
        self.previous = mem::take(&mut self.map);
    }

    /// Test-only: force a generation roll without filling the map, so a test
    /// can assert the generation shift and promotion on a small set of entries.
    #[cfg(test)]
    fn evict_if_needed_forced(&mut self) {
        self.advance_generation();
    }

    /// User-prompt rows for the render path (clones the cached rows). A user
    /// prompt wraps as one plain block with an angle-bracket lead and a
    /// 10k-char head+tail display cap — the model still gets the full text,
    /// only the display is capped so a hand-typed or piped-in huge prompt
    /// does not make the renderer iterate the full text each frame.
    pub fn user_rows(&mut self, text: &str, width: u16) -> Vec<String> {
        const USER_DISPLAY_CAP: usize = 10_000;
        let (h1, h2) = hash128(text);
        let key = Key {
            kind: 2,
            h1,
            h2,
            width,
            expanded: false,
        };
        if let Some(CachedRender::Plain { rows }) = self.get(&key) {
            return rows.clone();
        }
        self.evict_if_needed();
        let wrap_width = width.saturating_sub(1).max(1);
        let rows = wrap_plain_block(text, "> ", wrap_width, Some(USER_DISPLAY_CAP));
        self.map
            .insert(key, CachedRender::Plain { rows: rows.clone() });
        rows
    }

    /// User-prompt row count for the count path (no clone — reads the cached
    /// length). Matches user_rows so count==render.
    pub fn user_row_count(&mut self, text: &str, width: u16) -> usize {
        const USER_DISPLAY_CAP: usize = 10_000;
        let (h1, h2) = hash128(text);
        let key = Key {
            kind: 2,
            h1,
            h2,
            width,
            expanded: false,
        };
        if let Some(c) = self.get(&key) {
            return c.len();
        }
        self.evict_if_needed();
        let wrap_width = width.saturating_sub(1).max(1);
        let rows = wrap_plain_block(text, "> ", wrap_width, Some(USER_DISPLAY_CAP));
        let n = rows.len();
        self.map.insert(key, CachedRender::Plain { rows });
        n
    }

    /// Expanded-thought rows for the render path (clones the cached rows).
    /// Each logical line indented two spaces and wrapped to the pane width
    /// minus the indent — no char cap, reasoning is bounded by the model.
    pub fn thought_rows(&mut self, text: &str, width: u16) -> Vec<String> {
        let (h1, h2) = hash128(text);
        let key = Key {
            kind: 3,
            h1,
            h2,
            width,
            expanded: false,
        };
        if let Some(CachedRender::Plain { rows }) = self.get(&key) {
            return rows.clone();
        }
        self.evict_if_needed();
        let rows = wrap_indented_block(text, "  ", width);
        self.map
            .insert(key, CachedRender::Plain { rows: rows.clone() });
        rows
    }

    /// Expanded-thought row count for the count path (no clone). Matches
    /// thought_rows so count==render.
    pub fn thought_row_count(&mut self, text: &str, width: u16) -> usize {
        let (h1, h2) = hash128(text);
        let key = Key {
            kind: 3,
            h1,
            h2,
            width,
            expanded: false,
        };
        if let Some(c) = self.get(&key) {
            return c.len();
        }
        self.evict_if_needed();
        let rows = wrap_indented_block(text, "  ", width);
        let n = rows.len();
        self.map.insert(key, CachedRender::Plain { rows });
        n
    }

    /// Test-only current-generation entry count, to assert memoization (a
    /// repeat render is a hit and does not store a new entry). Counts the
    /// current map only; a rolled-over entry in the previous generation is not
    /// included until a lookup promotes it back.
    #[cfg(test)]
    pub fn entry_count(&self) -> usize {
        self.map.len()
    }

    /// Test-only: how many times this cache coloured a diff block.
    #[cfg(test)]
    pub fn diff_colour_runs(&self) -> usize {
        self.diff_colour_runs.get()
    }

    // ===== single-slot live-streaming caches =====
    //
    // The live assistant reply + live reasoning preview grow every delta, so
    // the content-hash LRU above never hits them and would pollute. These
    // single-slot variants hold ONE entry per kind (the current streaming
    // text), replaced on a miss — no LRU insert, no wholesale clear. The
    // durable agent/thought rows stay on the LRU (stable content, cache hits).

    /// Live assistant reply: styled + plain rows (same render as agent_rows,
    /// but the single slot, not the LRU). Clones the cached rows on the hit
    /// path; replaces the slot on a miss.
    pub fn live_agent_rows(&mut self, text: &str, width: u16) -> (Vec<Line<'static>>, Vec<String>) {
        let (h1, h2) = hash128(text);
        if let Some(e) = &self.live_agent
            && e.h1 == h1
            && e.h2 == h2
            && e.width == width
            && let LiveRender::Agent { lines, plain } = &e.render
        {
            return (lines.clone(), plain.clone());
        }
        let (lines, plain) =
            render_agent_text(detect_glyph_set().assistant_marker(), text, width as usize);
        self.live_agent = Some(LiveEntry {
            h1,
            h2,
            width,
            render: LiveRender::Agent {
                lines: lines.clone(),
                plain: plain.clone(),
            },
        });
        (lines, plain)
    }

    /// Live assistant reply row count (no clone — reads the cached length).
    pub fn live_agent_row_count(&mut self, text: &str, width: u16) -> usize {
        let (h1, h2) = hash128(text);
        if let Some(e) = &self.live_agent
            && e.h1 == h1
            && e.h2 == h2
            && e.width == width
        {
            return match &e.render {
                LiveRender::Agent { lines, .. } => lines.len(),
                _ => 0,
            };
        }
        let (lines, plain) =
            render_agent_text(detect_glyph_set().assistant_marker(), text, width as usize);
        let n = lines.len();
        self.live_agent = Some(LiveEntry {
            h1,
            h2,
            width,
            render: LiveRender::Agent { lines, plain },
        });
        n
    }

    /// Live reasoning preview: plain wrapped rows (no char cap — reasoning is
    /// bounded by the model; wraps via wrap_indented_block, no truncation, per
    /// the #10 fix). Single slot, not the LRU.
    pub fn live_reason_rows(&mut self, text: &str, width: u16) -> Vec<String> {
        let (h1, h2) = hash128(text);
        if let Some(e) = &self.live_reason
            && e.h1 == h1
            && e.h2 == h2
            && e.width == width
            && let LiveRender::Plain { rows } = &e.render
        {
            return rows.clone();
        }
        let rows = wrap_indented_block(text, "  ", width);
        self.live_reason = Some(LiveEntry {
            h1,
            h2,
            width,
            render: LiveRender::Plain { rows: rows.clone() },
        });
        rows
    }

    /// Live reasoning row count (no clone). Matches live_reason_rows so
    /// count==render.
    pub fn live_reason_row_count(&mut self, text: &str, width: u16) -> usize {
        let (h1, h2) = hash128(text);
        if let Some(e) = &self.live_reason
            && e.h1 == h1
            && e.h2 == h2
            && e.width == width
        {
            return match &e.render {
                LiveRender::Plain { rows } => rows.len(),
                _ => 0,
            };
        }
        let rows = wrap_indented_block(text, "  ", width);
        let n = rows.len();
        self.live_reason = Some(LiveEntry {
            h1,
            h2,
            width,
            render: LiveRender::Plain { rows },
        });
        n
    }

    /// Test-only: how many live slots are populated (0, 1, or 2). Used to
    /// assert the streaming text never pollutes the LRU map.
    #[cfg(test)]
    pub fn live_slot_count(&self) -> usize {
        self.live_agent.is_some() as usize + self.live_reason.is_some() as usize
    }
}

#[cfg(test)]
mod tests;
