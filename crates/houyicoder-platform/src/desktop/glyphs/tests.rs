//! Tests for this module.

use std::iter::once;

use unicode_width::UnicodeWidthStr;

use super::{
    CONSOLE_SPINNER_FRAMES, GlyphPreference, GlyphSet, HostFonts, RICH_SPINNER_FRAMES,
    SAFE_SPINNER_FRAMES, preference_from, resolve_glyph_set, resolve_glyph_set_from,
    resolve_mode_marks, resolve_spinner_frames,
};
use crate::desktop::terminal::env::TerminalEnv;

/// The arrow key labels stay ASCII in the safe grade and use the arrow
/// glyphs in the symbol grades, two key glyphs beside each other.
#[test]
fn test_arrow_key_labels() {
    assert_eq!(GlyphSet::Safe.up_down_label(), "Up/Down");
    assert_eq!(GlyphSet::Safe.left_right_label(), "Left/Right");
    assert_eq!(GlyphSet::Console.up_down_label(), "↑↓");
    assert_eq!(GlyphSet::Console.left_right_label(), "←→");
    assert_eq!(GlyphSet::Rich.up_down_label(), "↑↓");
    assert_eq!(GlyphSet::Rich.left_right_label(), "←→");
    for set in [GlyphSet::Safe, GlyphSet::Console, GlyphSet::Rich] {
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
    for set in [GlyphSet::Console, GlyphSet::Rich] {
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
/// in every grade under the ordinary width table, and the safe and console
/// grades stay one column under the CJK table too. The safe and console
/// grades fall back to ASCII so a legacy console font never paints a
/// missing-glyph box. The rich rule and separator dot are Ambiguous-width
/// punctuation, the exception the module documents for inline marks.
#[test]
fn test_approval_glyph_widths() {
    for set in [GlyphSet::Safe, GlyphSet::Console, GlyphSet::Rich] {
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
    for set in [GlyphSet::Safe, GlyphSet::Console] {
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
    assert_eq!(GlyphSet::Console.rule_char(), '-');
    assert_eq!(GlyphSet::Safe.delegation_marker(), "@");
    assert_eq!(GlyphSet::Console.delegation_marker(), "@");
}

/// Every glyph a row leads with, across all three grades, is exactly one
/// display column under both the ordinary and the CJK width rules. A glyph
/// that widened under either would push the text it leads on every row it
/// appears, which is the jitter this module exists to prevent. Assistant and
/// tool rows share one leading shape in every grade so color carries the role.
#[test]
fn test_marker_glyphs_one_column() {
    for set in [GlyphSet::Safe, GlyphSet::Console, GlyphSet::Rich] {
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
    assert_eq!(GlyphSet::Console.spinner_frames(), CONSOLE_SPINNER_FRAMES);
    assert_eq!(GlyphSet::Rich.spinner_frames(), RICH_SPINNER_FRAMES);
    for set in [
        SAFE_SPINNER_FRAMES,
        CONSOLE_SPINNER_FRAMES,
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
            Some("ghostty"),
            None,
            None,
            None,
            GlyphPreference::Safe,
            HostFonts::SystemSymbols
        ),
        GlyphSet::Safe
    );
    assert_eq!(
        resolve_glyph_set(
            None,
            None,
            None,
            None,
            GlyphPreference::Rich,
            HostFonts::SystemSymbols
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
            program,
            wt,
            wez,
            ghostty,
            GlyphPreference::Auto,
            HostFonts::SystemSymbols,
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
        let env = TerminalEnv::from_parts(None, None, None, None, kitty, alacritty, term);
        resolve_glyph_set_from(&env, GlyphPreference::Auto, HostFonts::SystemSymbols)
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
    let kitty = TerminalEnv::from_parts(None, None, None, None, Some("1"), None, None);
    assert_eq!(
        resolve_glyph_set_from(&kitty, GlyphPreference::Safe, HostFonts::SystemSymbols),
        GlyphSet::Safe
    );
    assert_eq!(
        resolve_glyph_set_from(&kitty, GlyphPreference::Auto, HostFonts::Windows),
        GlyphSet::Console
    );
}

/// An unknown terminal program answers Safe, which is the set that cannot
/// break: no identification, no claim about the font. An empty identifier
/// is the same as none, so the pure decision and the detector agree.
#[test]
fn test_unknown_terminal_safe() {
    let case = |program| {
        resolve_glyph_set(
            program,
            None,
            None,
            None,
            GlyphPreference::Auto,
            HostFonts::SystemSymbols,
        )
    };
    assert_eq!(case(None), GlyphSet::Safe);
    assert_eq!(case(Some("dvtm")), GlyphSet::Safe);
    assert_eq!(case(Some("")), GlyphSet::Safe);
}

/// A modern terminal on Windows resolves to Console so it gets neutral-width
/// geometric and punctuation marks covered by Cascadia Mono and Consolas
/// without reaching into technical or dingbat blocks, while unknown Windows
/// consoles stay Safe.
#[test]
fn test_windows_console_grade() {
    let case = |program, wt| {
        resolve_glyph_set(
            program,
            wt,
            None,
            None,
            GlyphPreference::Auto,
            HostFonts::Windows,
        )
    };
    assert_eq!(case(None, Some("session")), GlyphSet::Console);
    assert_eq!(case(Some("WezTerm"), None), GlyphSet::Console);
    assert_eq!(case(Some("vscode"), None), GlyphSet::Console);
    assert_eq!(case(None, None), GlyphSet::Safe);
    assert_eq!(GlyphSet::Console.assistant_marker(), "∙");
    assert_eq!(GlyphSet::Console.tool_marker(), "∙");
    assert_eq!(GlyphSet::Console.result_gutter(), "›");
    assert_eq!(GlyphSet::Console.down_mark(), "▾");
    assert_eq!(GlyphSet::Console.picker_cursor(), "▸ ");
    assert_eq!(
        GlyphSet::Safe.notice_marker(),
        "*",
        "safe notice marker avoids an exclamation alarm"
    );
}

/// System-symbol hosts use the star-breathing sequence on recognized
/// terminals, Windows console fonts use the eight-dot rotation, and unknown
/// terminals stay on the ASCII rotation.
#[test]
fn test_known_terminal_spinner_rich() {
    assert_eq!(
        resolve_spinner_frames(
            Some("iTerm.app"),
            None,
            None,
            None,
            GlyphPreference::Auto,
            HostFonts::SystemSymbols,
        ),
        RICH_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            None,
            Some("session"),
            None,
            None,
            GlyphPreference::Auto,
            HostFonts::Windows,
        ),
        CONSOLE_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            None,
            None,
            None,
            None,
            GlyphPreference::Auto,
            HostFonts::SystemSymbols,
        ),
        SAFE_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            Some("iTerm.app"),
            None,
            None,
            None,
            GlyphPreference::Safe,
            HostFonts::SystemSymbols,
        ),
        SAFE_SPINNER_FRAMES
    );
    assert_eq!(
        resolve_spinner_frames(
            None,
            None,
            None,
            None,
            GlyphPreference::Rich,
            HostFonts::Windows,
        ),
        RICH_SPINNER_FRAMES
    );
}

/// Mode marks unify manual mode on the hollow bullet across modern desktop
/// and Windows terminals while using neutral-width auto marks per font host.
#[test]
fn test_mode_marks_neutral_width() {
    let win = resolve_mode_marks(
        None,
        Some("session"),
        None,
        None,
        GlyphPreference::Auto,
        HostFonts::Windows,
    );
    assert_eq!(win, ("»", "◦"));
    let mac = resolve_mode_marks(
        Some("iTerm.app"),
        None,
        None,
        None,
        GlyphPreference::Auto,
        HostFonts::SystemSymbols,
    );
    assert_eq!(mac, ("⏵⏵", "◦"));
    let legacy = resolve_mode_marks(
        None,
        None,
        None,
        None,
        GlyphPreference::Auto,
        HostFonts::Windows,
    );
    assert_eq!(legacy, (">>", "o"));
    assert_eq!(
        resolve_mode_marks(
            Some("iTerm.app"),
            None,
            None,
            None,
            GlyphPreference::Safe,
            HostFonts::SystemSymbols,
        ),
        (">>", "o")
    );
    assert_eq!(
        resolve_mode_marks(
            None,
            None,
            None,
            None,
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
    assert_eq!(preference_from(Some("console")), GlyphPreference::Console);
    assert_eq!(preference_from(Some("CONSOLE")), GlyphPreference::Console);
    assert_eq!(
        resolve_glyph_set(
            Some("ghostty"),
            None,
            None,
            None,
            GlyphPreference::Console,
            HostFonts::SystemSymbols,
        ),
        GlyphSet::Console
    );
    assert_eq!(preference_from(Some("rich")), GlyphPreference::Rich);
    assert_eq!(preference_from(Some("RICH")), GlyphPreference::Rich);
    assert_eq!(preference_from(None), GlyphPreference::Auto);
    assert_eq!(preference_from(Some("nonsense")), GlyphPreference::Auto);
}
