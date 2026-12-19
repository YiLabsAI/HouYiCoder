//! Terminal environment markers shared by the glyph grade and the output
//! capability decisions. Both read the same variable set and the same
//! window-marker rule, so a terminal that earns the rich glyph grade also
//! reports the synchronized-output capability.

use std::env::var;

/// The terminal identity markers read from the process environment.
///
/// Values are stored only when non-empty, so a variable set to an empty
/// string counts as absent for every decision.
#[derive(Debug, Clone, Default)]
pub(crate) struct TerminalEnv {
    pub(crate) term_program: Option<String>,
    pub(crate) term: Option<String>,
    pub(crate) wt_session: Option<String>,
    pub(crate) wezterm: Option<String>,
    pub(crate) ghostty: Option<String>,
    pub(crate) kitty_window: Option<String>,
    pub(crate) alacritty_window: Option<String>,
}

impl TerminalEnv {
    /// Read the identifying variables from the process environment.
    pub(crate) fn from_process() -> Self {
        Self {
            term_program: read("TERM_PROGRAM"),
            term: read("TERM"),
            wt_session: read("WT_SESSION"),
            wezterm: read("WezTerm"),
            ghostty: read("GHOSTTY_RESOURCES_DIR"),
            kitty_window: read("KITTY_WINDOW_ID"),
            alacritty_window: read("ALACRITTY_WINDOW_ID"),
        }
    }

    /// Build a marker set from explicit values for derived decisions.
    pub(crate) fn from_parts(
        term_program: Option<&str>,
        wt_session: Option<&str>,
        wezterm: Option<&str>,
        ghostty: Option<&str>,
        kitty_window: Option<&str>,
        alacritty_window: Option<&str>,
        term: Option<&str>,
    ) -> Self {
        Self {
            term_program: non_empty(term_program),
            term: non_empty(term),
            wt_session: non_empty(wt_session),
            wezterm: non_empty(wezterm),
            ghostty: non_empty(ghostty),
            kitty_window: non_empty(kitty_window),
            alacritty_window: non_empty(alacritty_window),
        }
    }

    /// Whether the terminal is one whose fonts carry the rich glyph set.
    pub(crate) fn known_modern_terminal(&self) -> bool {
        self.term_program.as_deref().is_some_and(known_program)
            || self.wt_session.is_some()
            || self.wezterm.is_some()
            || self.ghostty.is_some()
            || self.has_window_marker()
    }

    /// Whether a window-id or term variable identifies a terminal that does
    /// not always set the program variable.
    pub(crate) fn has_window_marker(&self) -> bool {
        self.kitty_window.is_some()
            || self.alacritty_window.is_some()
            || matches!(self.term.as_deref(), Some("xterm-kitty" | "alacritty"))
    }
}

fn known_program(program: &str) -> bool {
    const PROGRAMS: [&str; 8] = [
        "ghostty",
        "WezTerm",
        "iTerm.app",
        "Apple_Terminal",
        "vscode",
        "kitty",
        "kitty.app",
        "alacritty",
    ];
    PROGRAMS
        .iter()
        .any(|name| program.eq_ignore_ascii_case(name))
}

fn read(name: &str) -> Option<String> {
    var(name).ok().filter(|value| !value.is_empty())
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.filter(|value| !value.is_empty()).map(str::to_string)
}
