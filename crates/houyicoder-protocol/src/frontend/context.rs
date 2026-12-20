//! The wire form of a context-window breakdown, returned to the frontend
//! over the wire so the TUI renders /context without importing the engine
//! or context crate. The engine breakdown carries a flat grid of filled
//! cells for the proportional-area visualization; the wire form owns the
//! same nested vec so it crosses any carrier with no lifetime leakage.
//! cache_breakpoint is a flat cell index (None until the cache tracker
//! lands); cells before it are cached prefix.

use serde::{Deserialize, Serialize};

use super::status::OccupancySource;

/// One category footprint in the context view, wire form. color_hint is a
/// palette index the renderer maps to a cell shade; is_deferred marks
/// categories the loop pushes out of the active window, is_reserved marks
/// categories the runtime carves out of the token budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryBreakdown {
    /// The display label (system / user / tools / free space / ...).
    pub label: String,
    /// Palette index the renderer maps to a shade for this category.
    pub color_hint: u8,
    /// Tokens this category occupies in the current window.
    pub tokens: u32,
    /// True when the category is deferred out of the active window.
    pub is_deferred: bool,
    /// True when the category is reserved against the token budget.
    pub is_reserved: bool,
}

/// One grid cell in the proportional-area view, wire form. category_idx
/// picks the row in categories that fills this cell; fullness is the share
/// of that cell the category covers (a boundary cell is partial).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GridCell {
    /// Index into categories for the category that fills this cell.
    pub category_idx: usize,
    /// Share of this cell the category covers (1.0 for a whole cell, the
    /// fractional part for a boundary cell).
    pub fullness: f32,
}

/// One memory row in the /context drill-down: a block of memory the request
/// carries, with the tokens it costs. The rows break the Memory category into
/// its sources and sum to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextFileEntry {
    /// What to show for this row: the name of a project memory file, the
    /// memory index with its entry count, or the recalled memories with theirs.
    ///
    /// Named path while a row could only be a file. A renamed field cannot
    /// degrade on its own, so the old name stays readable rather than forcing a
    /// version bump for a same-build peer.
    #[serde(alias = "path")]
    pub label: String,
    /// Tokens this block of memory occupies in the window.
    pub tokens: u32,
}

/// One skill row in the /context drill-down, wire form: where the skill came
/// from, its name, and the tokens its listing entry costs. A skill the listing
/// does not announce costs the window nothing, so it carries no tokens and
/// reports itself as not announced; the announced rows sum to the Skills
/// category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextSkillEntry {
    /// Discovery origin key, as the registry reports it (managed, user,
    /// project, claude_eco, agents, mcp).
    pub source: String,
    /// The skill name.
    pub name: String,
    /// Tokens the skill's listing entry costs; zero when the listing does not
    /// announce it.
    pub tokens: u32,
    /// Whether the listing announces this skill to the model. A skill it
    /// does not announce still shows here, marked so the reader knows the cost is
    /// absent because the skill is the user's to invoke.
    #[serde(default = "default_true")]
    pub announced: bool,
}

/// A row written before this field existed came from the announced listing
/// alone, so a payload without it describes an announced skill.
fn default_true() -> bool {
    true
}

/// One tool's footprint in the conversation, as the protocol carries it: how
/// many calls ran, the tokens their call blocks cost, and the tokens their
/// results cost. Ordered by total cost descending, so the heaviest consumer
/// reads first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolFootprint {
    /// The registered tool name.
    pub tool: String,
    /// Calls of this tool the assembled conversation holds.
    pub calls: u32,
    /// Tokens this tool's call blocks cost.
    pub call_tokens: u32,
    /// Tokens this tool's results cost.
    pub result_tokens: u32,
}

/// What delegated work costs the window that holds it. A child runs in its own
/// window, so its spend and what it returned are reported side by side rather
/// than netted into one figure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegatedContext {
    /// Tokens the returned child summaries occupy in this window.
    pub returned_tokens: u32,
    /// Total tokens the child sessions processed, summed over the returns.
    /// None when the returns did not all report their input: an unmeasured
    /// total is unknown, not zero.
    pub child_tokens: Option<u32>,
    /// Child returns the session log holds.
    pub returns: u32,
}

/// The data the context visualization renders, wire form. The grid is a
/// 2-D vec of cells whose proportions reflect each category's token share
/// of the scale basis; cache_breakpoint is a flat cell index separating
/// cached prefix from the rest (None until the cache tracker lands).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextBreakdown {
    /// The model id the runner drives.
    pub model: String,
    /// Tokens used across every category in the current window.
    pub total_tokens: u32,
    /// The provider-reported context window for the model.
    pub context_window: u32,
    /// Whether the reported occupancy is measured or estimated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupancy_source: Option<OccupancySource>,
    /// The compaction threshold the host reports: the automatic-compaction
    /// budget, or the pre-flight ceiling when automatic compaction is
    /// suppressed. The headline names it as auto-compaction only when the
    /// host reports automatic compaction enabled and the budget sits below
    /// the model window.
    #[serde(default)]
    pub auto_compact_budget_tokens: u32,
    /// Whether the host runs automatic compaction. When false the budget is
    /// the pre-flight refusal ceiling rather than an automatic fold threshold.
    #[serde(default)]
    pub auto_compact_enabled: bool,
    /// Per-category token footprints.
    pub categories: Vec<CategoryBreakdown>,
    /// The proportional-area grid the renderer draws, scaled to the basis.
    pub grid: Vec<Vec<GridCell>>,
    /// Flat cell index of the cache breakpoint (cached prefix before it).
    pub cache_breakpoint: Option<usize>,
    /// The memory sources the request carries, one row each: the project
    /// memory files, the frozen index, and the recalled memories. The rows sum
    /// to the Memory category in categories. Empty before the first
    /// measurement; the frontend renders those rows rather than keeping a pane
    /// cache of its own.
    #[serde(default)]
    pub memory_files: Vec<ContextFileEntry>,
    /// Every skill discovery found, one row each, each carrying whether the
    /// listing announces it. The rows the listing announces sum to the Skills
    /// category in categories; a row it does not announce reports no cost,
    /// because the window carries nothing of it. Empty when no skill registry
    /// is configured.
    #[serde(default)]
    pub skills: Vec<ContextSkillEntry>,
    /// When a compaction has run, the count of folded model steps and how
    /// many times compaction ran (for example "3 earlier steps (1x)"). None
    /// before the first compaction.
    #[serde(default)]
    pub compact_summary: Option<String>,
    /// Cache prefix token count (the byte-stable system prompt + tools that
    /// repeat across turns). Populated from the System prompt + Tools section
    /// token counts. None before the first build.
    #[serde(default)]
    pub cache_prefix_tokens: Option<u32>,
    /// Cache hit rate (cache_read / input_tokens, 0.0-1.0). None before the
    /// first provider response.
    #[serde(default)]
    pub cache_hit_rate: Option<f64>,
    /// Per-tool footprints of the conversation, heaviest first. Empty before
    /// the first measurement and on a session that ran no tool.
    #[serde(default)]
    pub tool_footprints: Vec<ToolFootprint>,
    /// The delegated work this window holds. None when the session ran no
    /// child, so a childless session reports nothing rather than zeros.
    #[serde(default)]
    pub delegated: Option<DelegatedContext>,
    /// What the session's stored blocks cost and how its assemblies carried
    /// them. None when the session has nothing to report about the store: it
    /// stored nothing, saved nothing, failed no save, and its log carries no
    /// block address. A session whose save failed still reports, because the
    /// failure is what this account exists to show.
    #[serde(default)]
    pub cas: Option<CasUsage>,
}

/// The unit an assembly's size figure counts in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CasSizeUnit {
    /// The log names no unit this build knows.
    #[default]
    Unknown,
    /// The figure counts tokens the assembly's tokenizer measured.
    Tokens,
    /// The figure counts the bytes of the carried forms.
    Bytes,
}

/// What the newest assembly carried from the block store, wire form.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CasAssemblyUsage {
    /// The assembly this account describes.
    pub assembly_id: u64,
    /// Blocks carried with their stored content.
    pub full: u64,
    /// Blocks carried as the inline preview of their marker.
    pub preview: u64,
    /// Blocks carried as the address alone.
    pub pointer: u64,
    /// Blocks whose stored content could not be read.
    pub unavailable: u64,
    /// Blocks whose form this build does not know.
    pub unclassified: u64,
    /// The assembled size of every form the assembly carried.
    pub size: u64,
    /// The unit the size counts in.
    pub unit: CasSizeUnit,
}

/// What the host's index covers, wire form. Absent when the host serves no
/// stored-result requests, which a reader must not read as an empty index.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CasIndexUsage {
    /// Results the index holds.
    pub indexed: u64,
    /// Whether the index had folded the whole log when it answered.
    pub complete: bool,
    /// Results the index found but could not read.
    pub corrupt: u64,
    /// The newest log event the index folded.
    pub as_of: Option<String>,
}

/// The session's stored-block account, wire form. A figure the log does not
/// carry is absent or reported as unknown, never as zero.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CasUsage {
    /// Results the session stored, counted once per capture that published
    /// its record block. None on a log written before the capture record
    /// existed, where a zero would claim the session stored nothing.
    pub results: Option<u64>,
    /// Distinct blocks the session's results address.
    pub blocks: u64,
    /// Raw bytes the session captured. None when no capture reported a size.
    pub raw_bytes: Option<u64>,
    /// Results whose capture reported no size, so raw_bytes is a floor. None
    /// when the result count itself is unknown.
    pub unmeasured_results: Option<u64>,
    /// Results whose stored copy failed to land.
    pub save_failed: Option<u64>,
    /// Results whose capture stopped the command before its output ended.
    pub truncated: Option<u64>,
    /// What the newest assembly carried. None on a log that records no
    /// assemblies, where the model view is unknown.
    pub assembly: Option<CasAssemblyUsage>,
    /// Reads of a stored result the model issued that delivered bytes.
    pub model_reads: u64,
    /// Reads a terminal view answered that delivered bytes. None until a record
    /// names the view as the reader, so a session whose terminal has no read
    /// path does not report a measured zero.
    pub ui_reads: Option<u64>,
    /// Reads that delivered nothing.
    pub failed_reads: u64,
    /// Reads whose actor or outcome this build does not know.
    pub unknown_reads: u64,
    /// Whether the log carries a read record, so a reader tells "read
    /// nothing" apart from "reads not recorded".
    pub reads_recorded: bool,
    /// Whether the build that wrote the log records the block store at all.
    pub tracked: bool,
    /// What the host's index covers, when the host serves stored results.
    pub indexed: Option<CasIndexUsage>,
}

/// Round the used share of a scale basis to a clamped whole percentage.
/// The status gauge and the context view both call this, so equal figures
/// print the same number in both places.
pub fn used_percent(used: u32, basis: u32) -> u32 {
    if basis == 0 {
        return 0;
    }
    ((used as f64 / basis as f64).clamp(0.0, 1.0) * 100.0).round() as u32
}

/// The context the economy threshold allows before a compaction is
/// considered, whatever the window.
pub const ECONOMY_COMPACT_TOKENS: u32 = 220_000;

/// The context past which a session compacts regardless of the economy
/// estimate.
pub const FORCE_COMPACT_TOKENS: u32 = 320_000;

/// The size at which the economy compaction gate considers a compaction.
///
/// Three fifths of a standard window keeps the estimate band in proportion
/// to the room the model offers: a 200k window reaches the gate at 120k,
/// while a 1M window hits the 220k cap. Below the cap the economy gate stays
/// below the force gate, leaving the estimate its decision band.
pub fn economy_compact_threshold(window: u32) -> u32 {
    ((u64::from(window) * 3 / 5) as u32).min(ECONOMY_COMPACT_TOKENS)
}

/// The size at which a session compacts regardless of cost.
///
/// Four fifths of the window restores the economy band on a standard window
/// (160k on a 200k window) while the 1M window keeps its 320k cap.
pub fn force_compact_threshold(window: u32) -> u32 {
    ((u64::from(window) * 4 / 5) as u32).min(FORCE_COMPACT_TOKENS)
}

impl ContextBreakdown {
    /// Full-scale token count the grid, headline, and percentages share:
    /// the model window when one is reported, otherwise the compaction
    /// budget or pre-flight ceiling.
    pub fn basis_tokens(&self) -> u32 {
        if self.context_window > 0 {
            self.context_window
        } else {
            self.auto_compact_budget_tokens
        }
    }

    /// Used share of the scale basis, clamped and rounded like the gauge.
    pub fn used_percent(&self) -> u32 {
        used_percent(self.total_tokens, self.basis_tokens())
    }

    /// The categories as the view draws them: deferred rows dropped, shares
    /// scaled down proportionally when the claimed tokens exceed the basis,
    /// and a free-space row restated to the remainder so the rows sum to the
    /// basis the headline and grid share. A breakdown with no free-space row
    /// keeps its claimed rows unchanged only while they fit the basis; tokens
    /// above the basis are still scaled. A zero basis skips the scaling.
    pub fn display_categories(&self) -> Vec<CategoryBreakdown> {
        let basis = self.basis_tokens();
        let mut rows: Vec<CategoryBreakdown> = self
            .categories
            .iter()
            .filter(|c| !c.is_deferred)
            .cloned()
            .collect();
        if basis == 0 {
            return rows;
        }
        let claimed: u64 = rows
            .iter()
            .filter(|c| c.label != "Free space")
            .map(|c| u64::from(c.tokens))
            .sum();
        if claimed > u64::from(basis) {
            for row in rows.iter_mut().filter(|c| c.label != "Free space") {
                row.tokens = (u64::from(row.tokens) * u64::from(basis) / claimed) as u32;
            }
            let kept: u32 = rows
                .iter()
                .filter(|c| c.label != "Free space")
                .map(|c| c.tokens)
                .sum();
            if let Some(largest) = rows
                .iter_mut()
                .filter(|c| c.label != "Free space")
                .max_by_key(|c| c.tokens)
            {
                largest.tokens += basis.saturating_sub(kept);
            }
        }
        let kept: u32 = rows
            .iter()
            .filter(|c| c.label != "Free space")
            .map(|c| c.tokens)
            .sum();
        if let Some(free) = rows.iter_mut().find(|c| c.label == "Free space") {
            free.tokens = basis.saturating_sub(kept);
        }
        rows
    }
}

/// Build the proportional-area grid the renderer draws: each category's cell
/// count reflects its token share of the scale basis, with reserved
/// categories allocated first and free space filling the rest. Pure-data over
/// the wire types, so the frontend can render the viz without an engine
/// dependency.
///
/// When target_height is provided (e.g. from legend rows count), the grid
/// height dynamically adapts so the left visual block matches or exceeds the
/// right legend, avoiding awkward layout under-runs.
pub fn build_grid(
    categories: &[CategoryBreakdown],
    basis_tokens: u32,
    terminal_cols: u16,
    target_height: Option<usize>,
) -> Vec<Vec<GridCell>> {
    if basis_tokens == 0 || categories.is_empty() {
        return Vec::new();
    }
    let narrow = terminal_cols < 80;
    let (w, base_h) = if basis_tokens >= 1_000_000 {
        (if narrow { 5 } else { 20 }, 10)
    } else {
        (if narrow { 5 } else { 10 }, if narrow { 5 } else { 10 })
    };
    let h = match target_height {
        Some(th) => base_h.max(th as u16),
        None => base_h,
    };
    let total = (w as usize) * (h as usize);
    let reserved_count: usize = categories
        .iter()
        .filter(|c| c.is_reserved)
        .map(|c| alloc_cells(c, basis_tokens, total))
        .sum();
    let free_target = total.saturating_sub(reserved_count);
    let free_idx = categories.iter().position(|c| c.label == "Free space");
    let mut cells: Vec<GridCell> = Vec::with_capacity(total);
    for (idx, c) in categories.iter().enumerate() {
        if c.is_reserved || c.is_deferred || c.label == "Free space" {
            continue;
        }
        push_cells(&mut cells, idx, c, total, basis_tokens);
        if cells.len() >= free_target {
            break;
        }
    }
    while cells.len() < free_target {
        cells.push(GridCell {
            category_idx: free_idx.unwrap_or(usize::MAX),
            fullness: 1.0,
        });
    }
    for (idx, c) in categories.iter().enumerate() {
        if !c.is_reserved {
            continue;
        }
        push_cells(&mut cells, idx, c, total, basis_tokens);
        if cells.len() >= total {
            break;
        }
    }
    cells.truncate(total);
    cells
        .chunks(w as usize)
        .map(|chunk| chunk.to_vec())
        .collect()
}

/// Cells a non-free category gets: max(1, round(exact)).
fn alloc_cells(c: &CategoryBreakdown, basis_tokens: u32, total: usize) -> usize {
    if c.tokens == 0 || c.label == "Free space" {
        return 0;
    }
    let exact = c.tokens as f64 / basis_tokens as f64 * total as f64;
    (exact.round() as usize).max(1)
}

/// Push a category's cells: whole full cells plus one partial boundary cell
/// whose fullness is the fractional part (round-down drops the fraction).
fn push_cells(
    cells: &mut Vec<GridCell>,
    idx: usize,
    c: &CategoryBreakdown,
    total: usize,
    basis_tokens: u32,
) {
    if c.tokens == 0 {
        return;
    }
    let exact = c.tokens as f64 / basis_tokens as f64 * total as f64;
    let whole = exact.floor() as usize;
    let frac = (exact - exact.floor()) as f32;
    let n_cells = alloc_cells(c, basis_tokens, total);
    for i in 0..n_cells {
        let fullness = if i == whole && frac > 0.0 { frac } else { 1.0 };
        cells.push(GridCell {
            category_idx: idx,
            fullness,
        });
    }
}

/// A representative ContextBreakdown for the no-runner / preview path, so the
/// /context view renders a real-shape grid before a live measurement exists.
/// The numbers mirror a typical session footprint; the grid is built via
/// build_grid.
pub fn stub_breakdown() -> ContextBreakdown {
    let window: u32 = 200_000;
    let cats: Vec<CategoryBreakdown> = vec![
        CategoryBreakdown {
            label: "System prompt".into(),
            color_hint: 39,
            tokens: 1_800,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "System tools".into(),
            color_hint: 244,
            tokens: 19_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Memory files".into(),
            color_hint: 203,
            tokens: 2_500,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Skills".into(),
            color_hint: 221,
            tokens: 1_800,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Messages".into(),
            color_hint: 61,
            tokens: 120_000,
            is_deferred: false,
            is_reserved: false,
        },
        CategoryBreakdown {
            label: "Free space".into(),
            color_hint: 245,
            tokens: window - 145_100,
            is_deferred: false,
            is_reserved: false,
        },
    ];
    let total: u32 = cats.iter().map(|c| c.tokens).sum();
    let grid = build_grid(&cats, window, 100, None);
    ContextBreakdown {
        model: "glm-5.2".into(),
        total_tokens: total,
        context_window: window,
        occupancy_source: None,
        auto_compact_budget_tokens: 0,
        auto_compact_enabled: false,
        categories: cats,
        grid,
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

#[cfg(test)]
mod tests;
