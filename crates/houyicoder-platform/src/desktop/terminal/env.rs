//! Terminal environment markers shared by the glyph grade and the output
//! capability decisions. Both read the terminal identity variables and the
//! same window-marker rule; glyph resolution additionally reads locale and
//! color signals, while the synchronized-output capability keeps its own
//! strict terminal whitelist.

use std::env::var;

/// The terminal identity, locale, and color markers read from the process
/// environment.
///
/// Values are stored only when non-empty, so a variable set to an empty
/// string counts as absent for every decision.
#[derive(Debug, Clone, Default)]
pub struct TerminalEnv {
    pub(crate) term_program: Option<String>,
    pub(crate) term: Option<String>,
    pub(crate) wt_session: Option<String>,
    pub(crate) wezterm: Option<String>,
    pub(crate) ghostty: Option<String>,
    pub(crate) kitty_window: Option<String>,
    pub(crate) alacritty_window: Option<String>,
    pub(crate) lc_all: Option<String>,
    pub(crate) lc_ctype: Option<String>,
    pub(crate) lang: Option<String>,
    pub(crate) colorterm: Option<String>,
}

impl TerminalEnv {
    /// Read the identifying, locale, and color variables from the process
    /// environment.
    pub fn from_process() -> Self {
        Self {
            term_program: read("TERM_PROGRAM"),
            term: read("TERM"),
            wt_session: read("WT_SESSION"),
            wezterm: read("WezTerm"),
            ghostty: read("GHOSTTY_RESOURCES_DIR"),
            kitty_window: read("KITTY_WINDOW_ID"),
            alacritty_window: read("ALACRITTY_WINDOW_ID"),
            lc_all: read("LC_ALL"),
            lc_ctype: read("LC_CTYPE"),
            lang: read("LANG"),
            colorterm: read("COLORTERM"),
        }
    }

    /// Start with every marker absent for a pure decision.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the TERM_PROGRAM marker.
    #[must_use]
    pub fn term_program(mut self, value: Option<&str>) -> Self {
        self.term_program = non_empty(value);
        self
    }

    /// Set the TERM marker.
    #[must_use]
    pub fn term(mut self, value: Option<&str>) -> Self {
        self.term = non_empty(value);
        self
    }

    /// Set the WT_SESSION marker.
    #[must_use]
    pub fn wt_session(mut self, value: Option<&str>) -> Self {
        self.wt_session = non_empty(value);
        self
    }

    /// Set the WezTerm marker.
    #[must_use]
    pub fn wezterm(mut self, value: Option<&str>) -> Self {
        self.wezterm = non_empty(value);
        self
    }

    /// Set the GHOSTTY_RESOURCES_DIR marker.
    #[must_use]
    pub fn ghostty(mut self, value: Option<&str>) -> Self {
        self.ghostty = non_empty(value);
        self
    }

    /// Set the KITTY_WINDOW_ID marker.
    #[must_use]
    pub fn kitty_window(mut self, value: Option<&str>) -> Self {
        self.kitty_window = non_empty(value);
        self
    }

    /// Set the ALACRITTY_WINDOW_ID marker.
    #[must_use]
    pub fn alacritty_window(mut self, value: Option<&str>) -> Self {
        self.alacritty_window = non_empty(value);
        self
    }

    /// Set the LC_ALL locale marker, first in POSIX precedence.
    #[must_use]
    pub fn lc_all(mut self, value: Option<&str>) -> Self {
        self.lc_all = non_empty(value);
        self
    }

    /// Set the LC_CTYPE locale marker, second in POSIX precedence.
    #[must_use]
    pub fn lc_ctype(mut self, value: Option<&str>) -> Self {
        self.lc_ctype = non_empty(value);
        self
    }

    /// Set the LANG locale marker, last in POSIX precedence.
    #[must_use]
    pub fn lang(mut self, value: Option<&str>) -> Self {
        self.lang = non_empty(value);
        self
    }

    /// Set the COLORTERM true-color marker.
    #[must_use]
    pub fn colorterm(mut self, value: Option<&str>) -> Self {
        self.colorterm = non_empty(value);
        self
    }

    /// Whether an interactive terminal can draw UTF-8. A valid terminal name
    /// must be present, and either the first non-empty locale variable must
    /// declare UTF-8 or the client must declare true color. The dumb and
    /// linux terminal names answer false because they do not carry UTF-8.
    pub(crate) fn is_utf8_terminal(&self) -> bool {
        let term_usable = self.term.as_deref().is_some_and(|term| {
            !term.is_empty()
                && !term.eq_ignore_ascii_case("dumb")
                && !term.eq_ignore_ascii_case("linux")
        });
        if !term_usable {
            return false;
        }
        let locale = self
            .lc_all
            .as_deref()
            .or(self.lc_ctype.as_deref())
            .or(self.lang.as_deref());
        let locale_utf8 = locale.is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        });
        let colorterm = self.colorterm.as_deref().is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("truecolor") || value.contains("24bit")
        });
        locale_utf8 || colorterm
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
