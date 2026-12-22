//! Tests for this module.

use std::iter::once;

use unicode_width::UnicodeWidthStr;

use super::{
    GlyphPreference, GlyphSet, HostFonts, PORTABLE_SPINNER_FRAMES, RICH_SPINNER_FRAMES,
    SAFE_SPINNER_FRAMES, preference_from, resolve_glyph_set, resolve_mode_marks,
    resolve_spinner_frames,
};
use crate::desktop::terminal::env::TerminalEnv;

fn env_parts(
    program: Option<&str>,
    wt_session: Option<&str>,
    wezterm: Option<&str>,
    ghostty: Option<&str>,
) -> TerminalEnv {
    TerminalEnv::new()
        .term_program(program)
        .wt_session(wt_session)
        .wezterm(wezterm)
        .ghostty(ghostty)
}

fn env_locale(
    term: Option<&str>,
    lc_all: Option<&str>,
    lc_ctype: Option<&str>,
    lang: Option<&str>,
    colorterm: Option<&str>,
) -> TerminalEnv {
    TerminalEnv::new()
        .term(term)
        .lc_all(lc_all)
        .lc_ctype(lc_ctype)
        .lang(lang)
        .colorterm(colorterm)
}

/// The arrow key labels stay ASCII in the safe grade and use the arrow
/// glyphs in the symbol grades, two key glyphs beside each other.
#[test]
fn test_arrow_key_labels() {
    assert_eq!(GlyphSet::Safe.up_down_label(), "Up/Down");
    assert_eq!(GlyphSet::Safe.left_right_label(), "Left/Right");
    assert_eq!(GlyphSet::Portable.up_down_label(), "↑↓");
    assert_eq!(GlyphSet::Portable.left_right_label(), "←→");
    assert_eq!(GlyphSet::Rich.up_down_label(), "↑↓");
    assert_eq!(GlyphSet::Rich.left_right_label(), "←→");
    for set in [GlyphSet::Safe, GlyphSet::Portable, GlyphSet::Rich] {
        assert!(
            set.up_down_label().chars().all(|c| !c.is_control()),
            "a hint label carries no control character"
        );
    }
    let safe_ud = GlyphSet::Safe.up_down_label();
    let safe_lr = GlyphSet::Safe.left_right_label();
    assert!(safe_ud.is_ascii(), "safe arrow label must be ASCII");
    assert!(safe_lr.is_ascii(), "safe arrow label must be ASCII");
    assert_eq!(safe_ud.width(), 7, "Up/Down occupies seven columns");
    assert_eq!(safe_lr.width(), 10, "Left/Right occupies ten columns");
    for set in [GlyphSet::Portable, GlyphSet::Rich] {
        assert_eq!(
            set.up_down_label().width(),
            2,
            "two arrow glyphs occupy two columns"
        );
        assert_eq!(
            set.left_right_label().width(),
            2,
            "two arrow glyphs occupy two columns"
        );
    }
}

/// Every Safe glyph is plain ASCII: no font can miss it and no width
/// table can disagree about it.
#[test]
fn test_safe_glyphs_ascii() {
    let safe = GlyphSet::Safe;
    let all = [
        safe.tool_marker(),
        safe.result_gutter(),
        safe.assistant_marker(),
        safe.notice_marker(),
        safe.down_mark(),
        safe.recap_prefix(),
        safe.picker_cursor(),
        safe.separator_dot(),
        safe.em_dash(),
        safe.ellipsis(),
        safe.toggle_on(),
        safe.toggle_off(),
        safe.toggle_pending(),
        safe.gate_open(),
        safe.gate_blocked(),
        safe.warning_marker(),
        safe.info_marker(),
        safe.paused(),
        safe.expand_mark(),
        safe.collapse_mark(),
        safe.timeline_cursor(),
        safe.delegation_marker(),
    ];
    for glyph in all {
        assert!(glyph.is_ascii(), "a Safe glyph must be ASCII: {glyph:?}");
    }
    assert!(safe.rule_char().is_ascii(), "a Safe rule must be ASCII");
    assert!(safe.timeline_bar_full().is_ascii());
    assert!(safe.timeline_instant().is_ascii());
    assert_eq!(safe.spinner_frames(), SAFE_SPINNER_FRAMES);
    assert_eq!(safe.spinner_frames(), [".", "o", "O", "o"]);
    assert_eq!(safe.expand_mark(), " +");
    assert_eq!(safe.collapse_mark(), " -");
    assert_eq!(safe.mode_marks(), ("=>", "o"));
    assert_eq!(safe.down_mark(), "v");
    for eighths in 1..8 {
        let partial = safe.timeline_bar_partial(eighths);
        assert!(
            partial.is_ascii(),
            "a Safe timeline bar partial must be ASCII"
        );
        assert_ne!(
            partial,
            safe.timeline_instant(),
            "a Safe instant is distinct from a partial bar mark"
        );
        assert_ne!(
            partial,
            safe.timeline_bar_full(),
            "a Safe partial bar mark is distinct from the full bar mark"
        );
    }
}

/// The approval card's separator rule and delegation marker stay one column
/// in every grade under the ordinary width table, and the safe and portable
/// grades stay one column under the CJK table too. The safe and portable
/// grades fall back to ASCII so a legacy console font never paints a
/// missing-glyph box. The rich rule and separator dot are Ambiguous-width
/// punctuation, the exception the module documents for inline marks.
#[test]
fn test_approval_glyph_widths() {
    for set in [GlyphSet::Safe, GlyphSet::Portable, GlyphSet::Rich] {
        let rule = set.rule_char().to_string();
        assert_eq!(rule.width(), 1, "the rule is one column in {set:?}");
        assert_eq!(
            set.delegation_marker().width(),
            1,
            "the delegation marker is one column in {set:?}"
        );
        assert_eq!(
            set.delegation_marker().width_cjk(),
            1,
            "the delegation marker is one column under CJK rules in {set:?}"
        );
        assert_eq!(
            set.separator_dot().width(),
            1,
            "the separator dot is one column in {set:?}"
        );
    }
    for set in [GlyphSet::Safe, GlyphSet::Portable] {
        assert_eq!(
            set.rule_char().to_string().width_cjk(),
            1,
            "the ASCII rule is one column under CJK rules in {set:?}"
        );
        assert_eq!(
            set.separator_dot().width_cjk(),
            1,
            "the ASCII separator dot is one column under CJK rules in {set:?}"
        );
    }
    assert_eq!(GlyphSet::Safe.rule_char(), '-');
    assert_eq!(GlyphSet::Portable.rule_char(), '-');
    assert_eq!(GlyphSet::Safe.delegation_marker(), "@");
    assert_eq!(GlyphSet::Portable.delegation_marker(), "@");
}

/// Every glyph a row leads with, across all three grades, is exactly one
/// display column under both the ordinary and the CJK width rules. A glyph
/// that widened under either would push the text it leads on every row it
/// appears, which is the jitter this module exists to prevent. Assistant and
/// tool rows share one leading shape in every grade so color carries the role.
#[test]
fn test_marker_glyphs_one_column() {
    for set in [GlyphSet::Safe, GlyphSet::Portable, GlyphSet::Rich] {
        assert_eq!(
            set.assistant_marker(),
            set.tool_marker(),
            "assistant and tool rows share one primary dot in {set:?}"
        );
        let leading = [
            set.tool_marker(),
            set.result_gutter(),
            set.assistant_marker(),
            set.notice_marker(),
            set.down_mark(),
            set.gate_open(),
            set.gate_blocked(),
            set.warning_marker(),
            set.info_marker(),
        ];
        for glyph in leading {
            for (glyph, width) in [
                (glyph, UnicodeWidthStr::width(glyph)),
                (glyph, UnicodeWidthStr::width_cjk(glyph)),
            ] {
                assert_eq!(
                    width, 1,
                    "a leading glyph must be one column: {glyph:?} (set {set:?})"
                );
            }
        }
        assert_eq!(
            UnicodeWidthStr::width(set.picker_cursor()),
            2,
            "the picker cursor is its glyph plus the separating space"
        );
        assert_eq!(
            UnicodeWidthStr::width(set.timeline_cursor()),
            2,
            "the timeline cursor is its glyph plus the separating space"
        );
        assert_eq!(
            UnicodeWidthStr::width_cjk(set.timeline_cursor()),
            2,
            "the timeline cursor is two columns under CJK rules too"
        );
        let timeline_marks = once(set.timeline_bar_full())
            .chain(once(set.timeline_instant()))
            .chain((1..8).map(|eighths| set.timeline_bar_partial(eighths)));
        for mark in timeline_marks {
            let text = mark.to_string();
            assert_eq!(
                UnicodeWidthStr::width(text.as_str()),
                1,
                "a timeline bar mark is one column: {mark:?} (set {set:?})"
            );
        }
        assert_eq!(
            UnicodeWidthStr::width_cjk(set.picker_cursor()),
            2,
            "the picker cursor is two columns under CJK rules too"
        );
        for mark in [
            set.recap_prefix(),
            set.toggle_on(),
            set.toggle_off(),
            set.toggle_pending(),
            set.paused(),
            set.expand_mark(),
            set.collapse_mark(),
        ] {
            assert_eq!(
                UnicodeWidthStr::width(mark),
                UnicodeWidthStr::width_cjk(mark),
                "a state mark keeps one width under both rules: {mark:?}"
            );
        }
    }
}

/// Every spinner frame, in every grade, is exactly one column. A frame
/// that widened would push the verb text on the frames it appears in.
#[test]
fn test_spinner_one_column() {
    assert_eq!(GlyphSet::Safe.spinner_frames(), SAFE_SPINNER_FRAMES);
    assert_eq!(GlyphSet::Portable.spinner_frames(), PORTABLE_SPINNER_FRAMES);
    assert_eq!(GlyphSet::Rich.spinner_frames(), RICH_SPINNER_FRAMES);
    for set in [
        SAFE_SPINNER_FRAMES,
        PORTABLE_SPINNER_FRAMES,
        RICH_SPINNER_FRAMES,
    ] {
        for frame in set {
            assert_eq!(
                UnicodeWidthStr::width(*frame),
                1,
                "a spinner frame must be one column: {frame:?}"
            );
            assert_eq!(
                UnicodeWidthStr::width_cjk(*frame),
                1,
                "a spinner frame must be one column under CJK rules: {frame:?}"
            );
        }
    }
}

/// A pinned preference wins over both the terminal and the host fonts,
/// which is what lets a user on an unrecognized terminal reach the rich
/// grade and one on a recognized terminal leave it.
#[test]
fn test_preference_pins_grade() {
    assert_eq!(
        resolve_glyph_set(
            &env_parts(Some("ghostty"), None, None, None),
            GlyphPreference::Safe,
            HostFonts::Apple,
        ),
        GlyphSet::Safe
    );
    assert_eq!(
        resolve_glyph_set(
            &env_parts(None, None, None, None),
            GlyphPreference::Rich,
            HostFonts::Apple,
        ),
        GlyphSet::Rich
    );
}

/// Terminals that identify themselves through a known variable answer
/// Rich; the unknown answer is Safe.
#[test]
fn test_known_terminal_rich() {
    let case = |program, wt, wez, ghostty| {
        resolve_glyph_set(
            &env_parts(program, wt, wez, ghostty),
            GlyphPreference::Auto,
            HostFonts::Apple,
        )
    };
    assert_eq!(case(Some("WezTerm"), None, None, None), GlyphSet::Rich);
    assert_eq!(
        case(Some("Apple_Terminal"), None, None, None),
        GlyphSet::Rich
    );
    assert_eq!(case(None, Some("session"), None, None), GlyphSet::Rich);
    assert_eq!(case(None, None, Some("1"), None), GlyphSet::Rich);
    assert_eq!(case(Some("ghostty"), None, None, None), GlyphSet::Rich);
    assert_eq!(case(Some("kitty"), None, None, None), GlyphSet::Rich);
    assert_eq!(case(Some("Alacritty"), None, None, None), GlyphSet::Rich);
}

/// A Kitty or Alacritty terminal is recognized from its window id or term
/// name when the program variable is absent, and empty markers count as none.
/// The new markers also follow the preference and host-font rules.
#[test]
fn test_terminal_markers_detected() {
    let rich = |kitty, alacritty, term| {
        let env = TerminalEnv::new()
            .kitty_window(kitty)
            .alacritty_window(alacritty)
            .term(term);
        resolve_glyph_set(&env, GlyphPreference::Auto, HostFonts::Apple)
    };
    assert_eq!(rich(Some("1"), None, None), GlyphSet::Rich, "kitty window");
    assert_eq!(rich(None, Some("1"), None), GlyphSet::Rich, "alacritty id");
    assert_eq!(
        rich(None, None, Some("xterm-kitty")),
        GlyphSet::Rich,
        "kitty term"
    );
    assert_eq!(
        rich(None, None, Some("alacritty")),
        GlyphSet::Rich,
        "alacritty term"
    );
    assert_eq!(
        rich(Some(""), Some(""), None),
        GlyphSet::Safe,
        "empty markers"
    );
    assert_eq!(rich(None, None, Some("xterm-256color")), GlyphSet::Safe);
    let utf8 = TerminalEnv::new()
        .term(Some("xterm-256color"))
        .lc_ctype(Some("C.UTF-8"));
    assert_eq!(
        resolve_glyph_set(&utf8, GlyphPreference::Auto, HostFonts::Unix),
        GlyphSet::Portable
    );
    let kitty = TerminalEnv::new().kitty_window(Some("1"));
    assert_eq!(
        resolve_glyph_set(&kitty, GlyphPreference::Safe, HostFonts::Apple),
        GlyphSet::Safe
    );
    assert_eq!(
        resolve_glyph_set(&kitty, GlyphPreference::Auto, HostFonts::Windows),
        GlyphSet::Portable
    );
    assert_eq!(
        resolve_glyph_set(&kitty, GlyphPreference::Auto, HostFonts::Unix),
        GlyphSet::Portable
    );
}

/// The legacy Windows console cannot draw the portable glyph set even when a
/// Unix shell layer inside it exports a UTF-8 locale and true-color marker.
#[test]
fn test_windows_conhost_stays_safe() {
    let conhost = env_locale(
        Some("xterm-256color"),
        None,
        None,
        Some("en_US.UTF-8"),
        Some("truecolor"),
    );
    assert_eq!(
        resolve_glyph_set(&conhost, GlyphPreference::Auto, HostFonts::Windows),
        GlyphSet::Safe
    );
    let modern = TerminalEnv::new()
        .wt_session(Some("session"))
        .term(Some("xterm-256color"))
        .lc_ctype(Some("en_US.UTF-8"));
    assert_eq!(
        resolve_glyph_set(&modern, GlyphPreference::Auto, HostFonts::Windows),
        GlyphSet::Portable
    );
}

/// The interactive UTF-8 predicate honors POSIX locale precedence and the
/// true-color fallback while rejecting terminal names that never carry UTF-8.
#[test]
fn test_utf8_terminal_signals() {
    let cases = [
        (
            "UTF-8 locale",
            env_locale(Some("xterm-256color"), None, None, Some("C.UTF-8"), None),
            true,
        ),
        (
            "utf8 spelling",
            env_locale(Some("xterm-256color"), None, None, Some("en_US.utf8"), None),
            true,
        ),
        (
            "LC_CTYPE fallback",
            env_locale(
                Some("xterm-256color"),
                None,
                Some("en_US.UTF-8"),
                Some("C"),
                None,
            ),
            true,
        ),
        (
            "empty LC_ALL falls back",
            env_locale(
                Some("xterm-256color"),
                Some(""),
                None,
                Some("en_US.UTF-8"),
                None,
            ),
            true,
        ),
        (
            "LC_ALL overrides LANG",
            env_locale(
                Some("xterm-256color"),
                Some("C"),
                None,
                Some("en_US.UTF-8"),
                None,
            ),
            false,
        ),
        (
            "truecolor fallback",
            env_locale(
                Some("xterm-256color"),
                Some("C"),
                None,
                None,
                Some("truecolor"),
            ),
            true,
        ),
        (
            "24bit fallback",
            env_locale(Some("xterm-256color"), None, None, Some("C"), Some("24BIT")),
            true,
        ),
        (
            "dumb terminal",
            env_locale(Some("dumb"), None, None, Some("C.UTF-8"), Some("truecolor")),
            false,
        ),
        (
            "linux terminal",
            env_locale(Some("LINUX"), None, None, Some("C.UTF-8"), None),
            false,
        ),
        (
            "missing TERM",
            env_locale(None, None, None, Some("C.UTF-8"), None),
            false,
        ),
        (
            "plain locale",
            env_locale(Some("xterm-256color"), None, None, Some("C"), None),
            false,
        ),
    ];
    for (name, env, expected) in cases {
        assert_eq!(env.is_utf8_terminal(), expected, "{name}");
        let grade = resolve_glyph_set(&env, GlyphPreference::Auto, HostFonts::Unix);
        let expected_grade = if expected {
            GlyphSet::Portable
        } else {
            GlyphSet::Safe
        };
        assert_eq!(grade, expected_grade, "{name}");
    }
}

/// macOS keeps the rich grade for known terminals, uses the portable grade for
/// other interactive UTF-8 sessions such as tmux, and falls back to safe ASCII.
#[test]
fn test_apple_utf8_session() {
    let tmux = env_locale(Some("tmux-256color"), None, None, Some("en_US.UTF-8"), None);
    assert_eq!(
        resolve_glyph_set(&tmux, GlyphPreference::Auto, HostFonts::Apple),
        GlyphSet::Portable
    );
    let plain = env_locale(Some("tmux-256color"), None, None, Some("C"), None);
    assert_eq!(
        resolve_glyph_set(&plain, GlyphPreference::Auto, HostFonts::Apple),
        GlyphSet::Safe
    );
}

fn assert_portable_marks(glyphs: GlyphSet) {
    assert_eq!(glyphs.tool_marker(), "∙");
    assert_eq!(glyphs.result_gutter(), "⎿");
    assert_eq!(glyphs.assistant_marker(), "∙");
    assert_eq!(glyphs.notice_marker(), "✻");
    assert_eq!(glyphs.down_mark(), "▾");
    assert_eq!(glyphs.expand_mark(), " ▸");
    assert_eq!(glyphs.collapse_mark(), " ▾");
    assert_eq!(glyphs.timeline_cursor(), "▸ ");
    assert_eq!(glyphs.picker_cursor(), "▸ ");
    assert_eq!(glyphs.mode_marks(), ("▸▸", "◦"));
    assert_eq!(glyphs.spinner_frames(), &["∙", "✢", "✶", "✻", "✶", "✢"]);
}

fn assert_portable_text(glyphs: GlyphSet) {
    assert_eq!(glyphs.toggle_on(), "[x]");
    assert_eq!(glyphs.toggle_off(), "[ ]");
    assert_eq!(glyphs.toggle_pending(), "[-]");
    assert_eq!(glyphs.gate_open(), "+");
    assert_eq!(glyphs.gate_blocked(), "x");
    assert_eq!(glyphs.paused(), "||");
    assert_eq!(glyphs.arrow(), "->");
    assert_eq!(glyphs.recap_prefix(), "» recap: ");
    assert_eq!(glyphs.rule_char(), '-');
    assert_eq!(glyphs.delegation_marker(), "@");
    assert_eq!(glyphs.separator_dot(), "-");
    assert_eq!(glyphs.em_dash(), "--");
    assert_eq!(glyphs.ellipsis(), "...");
    assert_eq!(glyphs.warning_marker(), "!");
    assert_eq!(glyphs.info_marker(), "i");
    assert_eq!(glyphs.up_down_label(), "↑↓");
    assert_eq!(glyphs.left_right_label(), "←→");
}

fn assert_portable_bars(glyphs: GlyphSet) {
    assert_eq!(glyphs.timeline_bar_full(), '█');
    assert_eq!(glyphs.timeline_instant(), '·');
    assert_eq!(
        (1..8)
            .map(|eighths| glyphs.timeline_bar_partial(eighths))
            .collect::<Vec<_>>(),
        vec!['▏', '▎', '▍', '▌', '▋', '▊', '▉']
    );
}

/// Every value of the portable grade is pinned so a mutation that introduces
/// an emoji fallback, a wider glyph, or a changed mark turns this test red.
#[test]
fn test_portable_glyph_table() {
    let glyphs = GlyphSet::Portable;
    assert_portable_marks(glyphs);
    assert_portable_text(glyphs);
    assert_portable_bars(glyphs);
}

fn assert_no_known_emoji_codepoint(mark: &str, forbidden: &[char]) {
    for c in mark.chars() {
        assert!(
            !forbidden.contains(&c),
            "portable mark {mark:?} contains known emoji-presentation codepoint U+{:04X}",
            c as u32
        );
    }
}

/// The portable grade must avoid the emoji-presentation codepoints known to
/// trigger color-font fallback in the higher grades. The guard is a concrete
/// list rather than a full Unicode property table, and it also checks the
/// widths of single-column marks and spinner frames.
#[test]
fn test_portable_avoids_emoji_marks() {
    const KNOWN_EMOJI_CODEPOINTS: [char; 6] = [
        '\u{2733}', '\u{23FA}', '\u{23F5}', '\u{23F8}', '\u{26A0}', '\u{2139}',
    ];
    let glyphs = GlyphSet::Portable;
    let single = [
        glyphs.tool_marker(),
        glyphs.result_gutter(),
        glyphs.assistant_marker(),
        glyphs.notice_marker(),
        glyphs.down_mark(),
        glyphs.gate_open(),
        glyphs.gate_blocked(),
        glyphs.warning_marker(),
        glyphs.info_marker(),
    ];
    for mark in single {
        assert_no_known_emoji_codepoint(mark, &KNOWN_EMOJI_CODEPOINTS);
        assert_eq!(UnicodeWidthStr::width(mark), 1, "{mark:?} is one column");
        assert_eq!(
            UnicodeWidthStr::width_cjk(mark),
            1,
            "{mark:?} is one column under CJK rules"
        );
    }
    let mut all: Vec<String> = vec![
        glyphs.recap_prefix().to_string(),
        glyphs.picker_cursor().to_string(),
        glyphs.toggle_on().to_string(),
        glyphs.toggle_off().to_string(),
        glyphs.toggle_pending().to_string(),
        glyphs.paused().to_string(),
        glyphs.expand_mark().to_string(),
        glyphs.collapse_mark().to_string(),
        glyphs.timeline_cursor().to_string(),
        glyphs.rule_char().to_string(),
        glyphs.delegation_marker().to_string(),
        glyphs.separator_dot().to_string(),
        glyphs.em_dash().to_string(),
        glyphs.ellipsis().to_string(),
        glyphs.timeline_bar_full().to_string(),
        glyphs.timeline_instant().to_string(),
        glyphs.up_down_label().to_string(),
        glyphs.left_right_label().to_string(),
    ];
    for eighths in 1..8 {
        all.push(glyphs.timeline_bar_partial(eighths).to_string());
    }
    let (auto, manual) = glyphs.mode_marks();
    all.push(auto.to_string());
    all.push(manual.to_string());
    for frame in glyphs.spinner_frames() {
        all.push((*frame).to_string());
    }
    for mark in &all {
        assert_no_known_emoji_codepoint(mark, &KNOWN_EMOJI_CODEPOINTS);
    }
    for frame in glyphs.spinner_frames() {
        assert_eq!(UnicodeWidthStr::width(*frame), 1, "{frame:?} is one column");
        assert_eq!(
            UnicodeWidthStr::width_cjk(*frame),
            1,
            "{frame:?} is one column under CJK rules"
        );
    }
}

/// An unknown terminal program answers Safe, which is the set that cannot
/// break: no identification, no claim about the font. An empty identifier
/// is the same as none, so the pure decision and the detector agree.
#[test]
fn test_unknown_terminal_safe() {
    let case = |program| {
        resolve_glyph_set(
            &env_parts(program, None, None, None),
            GlyphPreference::Auto,
            HostFonts::Apple,
        )
    };
    assert_eq!(case(None), GlyphSet::Safe);
    assert_eq!(case(Some("dvtm")), GlyphSet::Safe);
    assert_eq!(case(Some("")), GlyphSet::Safe);
}

/// A modern terminal on Windows resolves to Portable so it gets neutral-width
/// emoji-free marks carried by modern Windows console fonts, while unknown
/// Windows consoles stay Safe.
#[test]
fn test_windows_portable_grade() {
    let case = |program, wt| {
        resolve_glyph_set(
            &env_parts(program, wt, None, None),
            GlyphPreference::Auto,
            HostFonts::Windows,
        )
    };
    assert_eq!(case(None, Some("session")), GlyphSet::Portable);
    assert_eq!(case(Some("WezTerm"), None), GlyphSet::Portable);
    assert_eq!(case(Some("vscode"), None), GlyphSet::Portable);
    assert_eq!(case(None, None), GlyphSet::Safe);
    assert_eq!(GlyphSet::Portable.assistant_marker(), "∙");
    assert_eq!(GlyphSet::Portable.tool_marker(), "∙");
    assert_eq!(GlyphSet::Portable.result_gutter(), "⎿");
    assert_eq!(GlyphSet::Portable.notice_marker(), "✻");
    assert_eq!(GlyphSet::Portable.down_mark(), "▾");
    assert_eq!(GlyphSet::Portable.picker_cursor(), "▸ ");
    assert_eq!(GlyphSet::Portable.mode_marks(), ("▸▸", "◦"));
    assert_eq!(
        GlyphSet::Safe.notice_marker(),
        "*",
        "safe notice marker avoids an exclamation alarm"
    );
}

/// Rich hosts use the star-breathing sequence on recognized terminals,
/// portable hosts use the emoji-free star rotation, and unknown terminals stay
/// on the ASCII rotation.
#[test]
fn test_known_terminal_spinner_rich() {
    assert_eq!(
        resolve_spinner_frames(
            &env_parts(Some("iTerm.app"), None, None, None),
            GlyphPreference::Auto,
            HostFonts::Apple,
        ),
        RICH_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            &env_parts(None, Some("session"), None, None),
            GlyphPreference::Auto,
            HostFonts::Windows,
        ),
        PORTABLE_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            &env_parts(None, None, None, None),
            GlyphPreference::Auto,
            HostFonts::Apple,
        ),
        SAFE_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            &env_parts(Some("iTerm.app"), None, None, None),
            GlyphPreference::Safe,
            HostFonts::Apple,
        ),
        SAFE_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            &env_parts(None, None, None, None),
            GlyphPreference::Rich,
            HostFonts::Windows,
        ),
        RICH_SPINNER_FRAMES
    );
}

/// Mode marks keep the hollow bullet for manual mode across portable and rich
/// grades while using neutral-width auto marks per font host.
#[test]
fn test_mode_marks_neutral_width() {
    let win = resolve_mode_marks(
        &env_parts(None, Some("session"), None, None),
        GlyphPreference::Auto,
        HostFonts::Windows,
    );
    assert_eq!(win, ("▸▸", "◦"));
    let mac = resolve_mode_marks(
        &env_parts(Some("iTerm.app"), None, None, None),
        GlyphPreference::Auto,
        HostFonts::Apple,
    );
    assert_eq!(mac, ("⏵⏵", "◦"));
    let legacy = resolve_mode_marks(
        &env_parts(None, None, None, None),
        GlyphPreference::Auto,
        HostFonts::Windows,
    );
    assert_eq!(legacy, ("=>", "o"));
    assert_eq!(
        resolve_mode_marks(
            &env_parts(Some("iTerm.app"), None, None, None),
            GlyphPreference::Safe,
            HostFonts::Apple,
        ),
        ("=>", "o")
    );
    assert_eq!(
        resolve_mode_marks(
            &env_parts(None, None, None, None),
            GlyphPreference::Rich,
            HostFonts::Windows,
        ),
        ("⏵⏵", "◦")
    );
    for (auto_mark, manual_mark) in [win, mac, legacy] {
        for mark in [auto_mark, manual_mark] {
            assert_eq!(
                UnicodeWidthStr::width(mark),
                UnicodeWidthStr::width_cjk(mark),
                "mode mark keeps one width under CJK rules: {mark:?}"
            );
        }
    }
}

/// The setting accepts all three grade names, the alphabet name of the safe
/// grade, and either case.
#[test]
fn test_setting_names_grades() {
    for value in ["safe", "SAFE", "ascii", "Ascii"] {
        assert_eq!(
            preference_from(Some(value)),
            GlyphPreference::Safe,
            "{value} asks for the safe grade"
        );
    }
    for value in ["portable", "PORTABLE", "console", "CONSOLE"] {
        assert_eq!(
            preference_from(Some(value)),
            GlyphPreference::Portable,
            "{value} asks for the portable grade"
        );
    }
    assert_eq!(
        resolve_glyph_set(
            &env_parts(Some("ghostty"), None, None, None),
            GlyphPreference::Portable,
            HostFonts::Apple,
        ),
        GlyphSet::Portable
    );
    assert_eq!(preference_from(Some("rich")), GlyphPreference::Rich);
    assert_eq!(preference_from(Some("RICH")), GlyphPreference::Rich);
    assert_eq!(preference_from(None), GlyphPreference::Auto);
    assert_eq!(preference_from(Some("nonsense")), GlyphPreference::Auto);
}
