//! The glyph vocabulary the transcript draws with, in three grades.
//!
//! Safe is plain ASCII, present in every font. Portable is the neutral-width,
//! emoji-free subset carried by UTF-8 terminals and modern Windows terminals.
//! Rich is the symbol blocks a desktop terminal backed by system symbol fonts
//! carries. Every leading marker, gutter, cursor, toggle, gate mark, down
//! mark, and spinner frame keeps identical column width under both ordinary
//! and East-Asian width rules. Inline punctuation is the exception: the rich
//! forms are Ambiguous-width, so a renderer that wraps must measure them with
//! the terminal's own table rather than counting columns itself.

use std::env::var;
use std::sync::OnceLock;

use super::terminal::env::TerminalEnv;

/// Plain ASCII spinner frames for unknown terminals and legacy consoles.
pub const SAFE_SPINNER_FRAMES: &[&str] = &[".", "o", "O", "o"];

/// Emoji-free star frames for UTF-8 terminals and modern Windows terminals.
/// Every frame has neutral East-Asian width and no emoji property, so a
/// color-emoji fallback font never claims it.
pub const PORTABLE_SPINNER_FRAMES: &[&str] = &["∙", "✢", "✶", "✻", "✶", "✢"];

/// Star-breathing sequence for terminals backed by system symbol fonts. Every
/// frame has neutral East-Asian width so CJK terminals hold one column.
pub const RICH_SPINNER_FRAMES: &[&str] = &["∙", "✢", "✳", "✶", "✻", "✶", "✳", "✢"];

/// One glyph grade: the values a caller draws rows with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphSet {
    /// Plain ASCII only. Used for unknown terminals, legacy consoles without
    /// symbol font coverage, and an explicit safe override.
    Safe,
    /// Neutral-width, emoji-free glyphs for UTF-8 terminals and modern
    /// Windows terminals, covering geometric and dingbat marks without
    /// triggering a color-emoji fallback.
    Portable,
    /// The richer symbols, for desktop terminals backed by system symbol
    /// fonts: one column wide and font-covered on those hosts.
    Rich,
}

impl GlyphSet {
    /// The marker a tool call or finished delegation row leads with. Shares
    /// one shape with assistant_marker so color alone distinguishes a reply
    /// from an external action.
    #[must_use]
    pub fn tool_marker(&self) -> &'static str {
        match self {
            Self::Safe => "*",
            Self::Portable => "∙",
            Self::Rich => "⏺",
        }
    }

    /// The gutter a tool result or continuation row indents under its call.
    /// Portable and rich share the gutter mark; safe keeps a plain pipe.
    #[must_use]
    pub fn result_gutter(&self) -> &'static str {
        match self {
            Self::Safe => "|",
            Self::Portable | Self::Rich => "⎿",
        }
    }

    /// The marker the assistant's reply row leads with. Shares one shape with
    /// tool_marker in default foreground so primary utterances and tool calls
    /// read as one column vocabulary differentiated by color.
    #[must_use]
    pub fn assistant_marker(&self) -> &'static str {
        self.tool_marker()
    }

    /// The marker a system notice, reasoning summary, or memory receipt row
    /// leads with. All grades stay calm rather than using an exclamation
    /// mark, which reads as a warning; portable and rich share the star.
    #[must_use]
    pub fn notice_marker(&self) -> &'static str {
        match self {
            Self::Safe => "*",
            Self::Portable | Self::Rich => "✻",
        }
    }

    /// The downward mark on the scrollback jump badge. Uses the neutral-width
    /// small downward triangle on portable and rich hosts so East-Asian width
    /// tables never widen the badge rectangle; safe keeps the ASCII letter.
    #[must_use]
    pub fn down_mark(&self) -> &'static str {
        match self {
            Self::Safe => "v",
            Self::Portable | Self::Rich => "▾",
        }
    }

    /// The mark a collapsed toggleable row trails, with its leading space.
    /// Portable and rich share the small triangle; the safe grade keeps the
    /// plain ASCII plus.
    #[must_use]
    pub fn expand_mark(&self) -> &'static str {
        match self {
            Self::Safe => " +",
            Self::Portable | Self::Rich => " ▸",
        }
    }

    /// The mark an expanded toggleable row trails, with its leading space.
    /// Portable and rich share the small triangle; the safe grade keeps the
    /// plain ASCII minus.
    #[must_use]
    pub fn collapse_mark(&self) -> &'static str {
        match self {
            Self::Safe => " -",
            Self::Portable | Self::Rich => " ▾",
        }
    }

    /// The marker a toggle in its on state shows.
    #[must_use]
    pub fn toggle_on(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "[x]",
            Self::Rich => "◉",
        }
    }

    /// The marker a toggle in its off state shows.
    #[must_use]
    pub fn toggle_off(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "[ ]",
            Self::Rich => "◌",
        }
    }

    /// The marker a toggle shows while its change is running. The pane
    /// colours it apart from a completed state, and the mark itself differs
    /// from both completed marks so a test can tell the states apart.
    #[must_use]
    pub fn toggle_pending(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "[-]",
            Self::Rich => "◍",
        }
    }

    /// The gate mark a row shows when it can be used.
    #[must_use]
    pub fn gate_open(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "+",
            Self::Rich => "✓",
        }
    }

    /// The gate mark a row shows when it is blocked.
    #[must_use]
    pub fn gate_blocked(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "x",
            Self::Rich => "✗",
        }
    }

    /// The mark a paused queue item or a stalled run shows.
    #[must_use]
    pub fn paused(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "||",
            Self::Rich => "⏸",
        }
    }

    /// The mark a row that is next in line shows. The ASCII arrow across
    /// grades: the drawn arrow is Ambiguous-width, so it would widen the
    /// row it leads on a CJK terminal.
    #[must_use]
    pub fn arrow(&self) -> &'static str {
        "->"
    }

    /// The cursor a trajectory timeline row leads with when selected,
    /// including its trailing space.
    #[must_use]
    pub fn timeline_cursor(&self) -> &'static str {
        match self {
            Self::Safe => "> ",
            Self::Portable | Self::Rich => "▸ ",
        }
    }

    /// The mark a trajectory timeline bar draws for a whole column.
    #[must_use]
    pub fn timeline_bar_full(&self) -> char {
        match self {
            Self::Safe => '#',
            Self::Portable | Self::Rich => '█',
        }
    }

    /// The mark a trajectory timeline bar draws for a partial column, one to
    /// seven eighths of its width.
    #[must_use]
    pub fn timeline_bar_partial(&self, eighths: usize) -> char {
        match self {
            Self::Safe => match eighths {
                1 => '.',
                2 => ':',
                3 => ';',
                4 => '=',
                5 => '+',
                6 => '*',
                _ => '%',
            },
            Self::Portable | Self::Rich => match eighths {
                1 => '▏',
                2 => '▎',
                3 => '▍',
                4 => '▌',
                5 => '▋',
                6 => '▊',
                7 => '▉',
                _ => '█',
            },
        }
    }

    /// The mark a trajectory timeline bar draws for a zero-duration row. The
    /// safe form is distinct from every partial and full bar mark.
    #[must_use]
    pub fn timeline_instant(&self) -> char {
        match self {
            Self::Safe => '-',
            Self::Portable | Self::Rich => '·',
        }
    }

    /// The prefix a recap row leads with, including its trailing space.
    /// Every form is Neutral-width so the row's leading columns hold.
    #[must_use]
    pub fn recap_prefix(&self) -> &'static str {
        match self {
            Self::Safe => "* recap: ",
            Self::Portable | Self::Rich => "» recap: ",
        }
    }

    /// The cursor a picker highlights the selected row with, including its
    /// trailing space.
    #[must_use]
    pub fn picker_cursor(&self) -> &'static str {
        match self {
            Self::Safe => "> ",
            Self::Portable => "▸ ",
            Self::Rich => "❯ ",
        }
    }

    /// The horizontal rule character an approval card's separator row repeats.
    /// The rich grade draws a box rule; the other grades use a plain hyphen so
    /// legacy console fonts never paint a missing-glyph box.
    #[must_use]
    pub fn rule_char(&self) -> char {
        match self {
            Self::Safe | Self::Portable => '-',
            Self::Rich => '─',
        }
    }

    /// The marker that prefixes a delegated child's approval ask. The rich
    /// grade draws the stacked-window mark; the other grades keep one ASCII
    /// column so the header reads the same on every font.
    #[must_use]
    pub fn delegation_marker(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "@",
            Self::Rich => "\u{29c9}",
        }
    }

    /// The inline separator between two facts on one line.
    #[must_use]
    pub fn separator_dot(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "-",
            Self::Rich => "·",
        }
    }

    /// The em dash used inside a sentence.
    #[must_use]
    pub fn em_dash(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "--",
            Self::Rich => "—",
        }
    }

    /// The ellipsis a truncation ends with. The safe and console forms are
    /// three columns wide, so a caller measures the mark with the
    /// display-width table instead of assuming one column; a single dot would
    /// read as the end of a sentence rather than as a cut.
    #[must_use]
    pub fn ellipsis(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "...",
            Self::Rich => "…",
        }
    }

    /// The marker a warning suggestion row leads with. Symbol hosts use the
    /// single-column warning sign; console and safe hosts use ASCII.
    #[must_use]
    pub fn warning_marker(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "!",
            Self::Rich => "\u{26A0}",
        }
    }

    /// The marker an informational suggestion row leads with. Symbol hosts
    /// use the single-column information source mark; console and safe hosts
    /// use ASCII.
    #[must_use]
    pub fn info_marker(&self) -> &'static str {
        match self {
            Self::Safe | Self::Portable => "i",
            Self::Rich => "\u{2139}",
        }
    }

    /// The spinner frames for this grade, every frame one column wide.
    #[must_use]
    pub fn spinner_frames(&self) -> &'static [&'static str] {
        match self {
            Self::Safe => SAFE_SPINNER_FRAMES,
            Self::Portable => PORTABLE_SPINNER_FRAMES,
            Self::Rich => RICH_SPINNER_FRAMES,
        }
    }

    /// The status-bar permission mode marks (auto, manual) for this grade.
    #[must_use]
    pub fn mode_marks(&self) -> (&'static str, &'static str) {
        match self {
            Self::Safe => ("=>", "o"),
            Self::Portable => ("▸▸", "◦"),
            Self::Rich => ("⏵⏵", "◦"),
        }
    }

    /// The vertical arrow keys as a key-hint label. Arrows are ambiguous
    /// width, so a CJK terminal may give each one two columns; the safe grade
    /// keeps plain ASCII names so hint widths stay predictable.
    #[must_use]
    pub fn up_down_label(&self) -> &'static str {
        match self {
            Self::Safe => "Up/Down",
            Self::Portable | Self::Rich => "↑↓",
        }
    }

    /// The horizontal arrow keys as a key-hint label, on the same rule as
    /// up_down_label.
    #[must_use]
    pub fn left_right_label(&self) -> &'static str {
        match self {
            Self::Safe => "Left/Right",
            Self::Portable | Self::Rich => "←→",
        }
    }
}

/// What the environment asked for. Auto is the ordinary case; the explicit
/// variants let a user select a grade when auto-detection does not match
/// their font.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphPreference {
    /// Decide from the terminal and the host fonts.
    Auto,
    /// Draw with the safe ASCII grade whatever the detection says.
    Safe,
    /// Draw with the portable neutral-width grade whatever detection says.
    Portable,
    /// Draw with the rich symbol grade whatever the detection says.
    Rich,
}

/// Which fonts and rendering stack the host draws with. Measured apart from
/// the terminal identifier because the two are not the same question: a
/// modern terminal on Linux still avoids the rich grade's colored emoji
/// fallback, and a legacy Windows console cannot draw the portable set at
/// all even when the shell reports UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFonts {
    /// A macOS host: modern terminals render through system symbol fonts,
    /// while other interactive UTF-8 sessions fall back to the portable set.
    Apple,
    /// A Windows host: modern terminals draw the portable set, while legacy
    /// consoles stay on safe ASCII whatever the shell reports.
    Windows,
    /// A Unix host: modern or interactive UTF-8 terminals draw the portable
    /// set, avoiding colored emoji fallback, and everything else stays safe.
    Unix,
}

/// The grade the running terminal should draw static markers with, decided
/// from a terminal environment snapshot and the fonts the host resolves to.
/// Pure over its inputs so the decision is testable without the process
/// environment; detect_glyph_set is the process-level entry point.
#[must_use]
pub fn resolve_glyph_set(
    env: &TerminalEnv,
    preference: GlyphPreference,
    fonts: HostFonts,
) -> GlyphSet {
    match preference {
        GlyphPreference::Safe => return GlyphSet::Safe,
        GlyphPreference::Portable => return GlyphSet::Portable,
        GlyphPreference::Rich => return GlyphSet::Rich,
        GlyphPreference::Auto => {}
    }
    match fonts {
        HostFonts::Apple => {
            if env.known_modern_terminal() {
                GlyphSet::Rich
            } else if env.is_utf8_terminal() {
                GlyphSet::Portable
            } else {
                GlyphSet::Safe
            }
        }
        HostFonts::Windows => {
            if env.known_modern_terminal() {
                GlyphSet::Portable
            } else {
                GlyphSet::Safe
            }
        }
        HostFonts::Unix => {
            if env.known_modern_terminal() || env.is_utf8_terminal() {
                GlyphSet::Portable
            } else {
                GlyphSet::Safe
            }
        }
    }
}

/// Resolve the spinner frame slice for the given terminal environment and
/// host fonts. Rich hosts get the full star-breathing sequence, portable hosts
/// get the emoji-free star rotation, and safe hosts get the plain ASCII
/// rotation.
#[must_use]
pub fn resolve_spinner_frames(
    env: &TerminalEnv,
    preference: GlyphPreference,
    fonts: HostFonts,
) -> &'static [&'static str] {
    resolve_glyph_set(env, preference, fonts).spinner_frames()
}

/// The grade the process's own terminal reports, decided once. Unidentified
/// terminals without a UTF-8 signal answer Safe, which cannot break.
#[must_use]
pub fn detect_glyph_set() -> GlyphSet {
    static SET: OnceLock<GlyphSet> = OnceLock::new();
    *SET.get_or_init(|| {
        let env = TerminalEnv::from_process();
        resolve_glyph_set(
            &env,
            preference_from(env_var("HOUYICODER_GLYPHS").as_deref()),
            host_fonts(),
        )
    })
}

/// The spinner frames for the running terminal, decided once.
#[must_use]
pub fn detect_spinner_frames() -> &'static [&'static str] {
    static FRAMES: OnceLock<&'static [&'static str]> = OnceLock::new();
    FRAMES.get_or_init(|| detect_glyph_set().spinner_frames())
}

/// Resolve the status-bar permission mode marks (auto, manual) for the given
/// terminal environment and host fonts. Portable and rich share the calm
/// hollow bullet for manual mode, while portable uses the compact double
/// triangle in place of the rich double triangle. Every mark keeps neutral
/// East-Asian width.
#[must_use]
pub fn resolve_mode_marks(
    env: &TerminalEnv,
    preference: GlyphPreference,
    fonts: HostFonts,
) -> (&'static str, &'static str) {
    resolve_glyph_set(env, preference, fonts).mode_marks()
}

/// The status-bar permission mode marks (auto, manual) for the running
/// terminal, decided once.
#[must_use]
pub fn detect_mode_marks() -> (&'static str, &'static str) {
    static MARKS: OnceLock<(&'static str, &'static str)> = OnceLock::new();
    *MARKS.get_or_init(|| detect_glyph_set().mode_marks())
}

/// The setting a user sets to select a grade when auto-detection does not
/// match their font. Rich, portable, and safe are accepted, plus ascii for
/// safe and console as an alias for portable.
pub const GLYPH_SET_ENV: &str = "HOUYICODER_GLYPHS";

/// The preference this setting value asks for. Grade names, the safe alphabet
/// name, and the portable legacy alias are accepted, in either case.
fn preference_from(value: Option<&str>) -> GlyphPreference {
    match value {
        Some(value)
            if value.eq_ignore_ascii_case("safe") || value.eq_ignore_ascii_case("ascii") =>
        {
            GlyphPreference::Safe
        }
        Some(value)
            if value.eq_ignore_ascii_case("portable") || value.eq_ignore_ascii_case("console") =>
        {
            GlyphPreference::Portable
        }
        Some(value) if value.eq_ignore_ascii_case("rich") => GlyphPreference::Rich,
        _ => GlyphPreference::Auto,
    }
}

/// The fonts this build's host resolves terminal glyphs through.
const fn host_fonts() -> HostFonts {
    #[cfg(target_os = "macos")]
    {
        HostFonts::Apple
    }
    #[cfg(target_os = "windows")]
    {
        HostFonts::Windows
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        HostFonts::Unix
    }
}

/// The environment variable read as an owned string, or None when unset.
fn env_var(name: &str) -> Option<String> {
    var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests;
