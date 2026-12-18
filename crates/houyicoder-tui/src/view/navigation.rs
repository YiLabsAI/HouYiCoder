//! Shared pane navigation presentation.
//!
//! Tab headers and key-action footers use one visual grammar so sibling panes
//! do not drift in spacing, active markers, action verbs, or hierarchy hints.

use std::cell::Cell;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use houyicoder_platform::desktop::glyphs::{GlyphSet, detect_glyph_set};

use crate::view::line_wrap::max_scroll_offset;

/// The key half of a footer hint. Arrow labels resolve through the active
/// glyph set; single letters stay lowercase as keyboard names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyLabel {
    Enter,
    Esc,
    Tab,
    ShiftTab,
    TabLeftRight,
    CtrlO,
    CtrlC,
    CtrlX,
    CtrlA,
    PgUpDown,
    HomeEnd,
    UpDown,
    LeftRight,
    ShiftUpDown,
    EnterT,
    Char(char),
}

impl KeyLabel {
    /// The rendered key name under the given glyph grade.
    fn text(self, glyphs: GlyphSet) -> String {
        match self {
            Self::Enter => "Enter".to_string(),
            Self::Esc => "Esc".to_string(),
            Self::Tab => "Tab".to_string(),
            Self::ShiftTab => "Shift+Tab".to_string(),
            Self::TabLeftRight => format!("Tab/{}", glyphs.left_right_label()),
            Self::CtrlO => "Ctrl+O".to_string(),
            Self::CtrlC => "Ctrl+C".to_string(),
            Self::CtrlX => "Ctrl+X".to_string(),
            Self::CtrlA => "Ctrl+A".to_string(),
            Self::PgUpDown => "PgUp/PgDn".to_string(),
            Self::HomeEnd => "Home/End".to_string(),
            Self::UpDown => glyphs.up_down_label().to_string(),
            Self::LeftRight => glyphs.left_right_label().to_string(),
            Self::ShiftUpDown => format!("Shift+{}", glyphs.up_down_label()),
            Self::EnterT => "Enter/t".to_string(),
            Self::Char(c) => c.to_string(),
        }
    }
}

/// The action half of a footer hint. Each variant is one canonical word or
/// phrase so sibling panes cannot drift into synonyms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionLabel {
    Select,
    Open,
    Back,
    Close,
    Cancel,
    Confirm,
    Save,
    Scroll,
    Page,
    Filter,
    Search,
    Stop,
    Background,
    Toggle,
    Remove,
    Restore,
    Add,
    Run,
    Insert,
    InsertAll,
    Resume,
    Quit,
    SwitchTab,
    SwitchScope,
    Adjust,
    Choose,
    Replace,
    Newline,
    Rename,
    Keep,
    Drop,
    NextIssue,
    NextSlow,
    ReadAgain,
    Copy,
    Next,
    Prev,
    Approve,
    Reject,
    Replay,
    Restart,
    Reconnect,
    Rework,
    Expand,
    Collapse,
    AllWorkspaces,
    ThisWorkspace,
}

impl ActionLabel {
    fn text(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Open => "open",
            Self::Back => "back",
            Self::Close => "close",
            Self::Cancel => "cancel",
            Self::Confirm => "confirm",
            Self::Save => "save",
            Self::Scroll => "scroll",
            Self::Page => "page",
            Self::Filter => "filter",
            Self::Search => "search",
            Self::Stop => "stop",
            Self::Background => "background",
            Self::Toggle => "toggle",
            Self::Remove => "remove",
            Self::Restore => "restore",
            Self::Add => "add",
            Self::Run => "run",
            Self::Insert => "insert",
            Self::InsertAll => "insert all",
            Self::Resume => "resume",
            Self::Quit => "quit",
            Self::SwitchTab => "switch tab",
            Self::SwitchScope => "switch scope",
            Self::Adjust => "adjust",
            Self::Choose => "choose",
            Self::Replace => "replace",
            Self::Newline => "newline",
            Self::Rename => "rename",
            Self::Keep => "keep",
            Self::Drop => "drop",
            Self::NextIssue => "next issue",
            Self::NextSlow => "next slow",
            Self::ReadAgain => "read again",
            Self::Copy => "copy",
            Self::Next => "next",
            Self::Prev => "prev",
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::Replay => "replay",
            Self::Restart => "restart",
            Self::Reconnect => "reconnect",
            Self::Rework => "rework",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::AllWorkspaces => "switch scope (all workspaces)",
            Self::ThisWorkspace => "switch scope (this workspace)",
        }
    }
}

/// One key-and-action pair in a footer hint line.
pub(crate) type HintPair = (KeyLabel, ActionLabel);

/// The dim separator between hint pairs.
const HINT_SEPARATOR: &str = " \u{00b7} ";

fn pair_spans(pair: HintPair, glyphs: GlyphSet) -> [Span<'static>; 2] {
    let (key, action) = pair;
    [
        Span::styled(
            key.text(glyphs),
            Style::new()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" {}", action.text()),
            Style::new().fg(Color::DarkGray),
        ),
    ]
}

fn pair_text(pair: HintPair, glyphs: GlyphSet) -> String {
    let (key, action) = pair;
    format!("{} {}", key.text(glyphs), action.text())
}

fn hint_line_with(pairs: &[HintPair], glyphs: GlyphSet) -> Line<'static> {
    let mut spans: Vec<Span> = Vec::new();
    for (i, pair) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(
                HINT_SEPARATOR,
                Style::new().fg(Color::DarkGray),
            ));
        }
        spans.extend(pair_spans(*pair, glyphs));
    }
    Line::from(spans)
}

/// Build a footer key-hint line from typed key-action pairs.
pub(crate) fn key_hint(pairs: &[HintPair]) -> Line<'static> {
    hint_line_with(pairs, detect_glyph_set())
}

/// The rendered label of one key under the active glyph set, for callers
/// that weave a key name into a sentence instead of rendering a hint line.
pub(crate) fn key_text(key: KeyLabel) -> String {
    key.text(detect_glyph_set())
}

/// A plain-text footer hint line for callers that embed the pairs inside a
/// title or notice instead of rendering styled spans.
pub(crate) fn key_hint_text(pairs: &[HintPair]) -> String {
    let glyphs = detect_glyph_set();
    pairs
        .iter()
        .map(|pair| pair_text(*pair, glyphs))
        .collect::<Vec<_>>()
        .join(HINT_SEPARATOR)
}

fn hint_fit_with(pairs: &[HintPair], max_width: u16, glyphs: GlyphSet) -> Line<'static> {
    let limit = usize::from(max_width);
    let mut kept: Vec<HintPair> = Vec::new();
    let mut used = 0usize;
    for pair in pairs {
        let width = UnicodeWidthStr::width(pair_text(*pair, glyphs).as_str());
        let separator = if kept.is_empty() {
            0
        } else {
            UnicodeWidthStr::width(HINT_SEPARATOR)
        };
        if used + separator + width > limit {
            break;
        }
        used += separator + width;
        kept.push(*pair);
    }
    hint_line_with(&kept, glyphs)
}

/// Build a footer key-hint line that drops whole pairs from the tail when
/// the width cannot hold them, never clipping a key or an action word.
pub(crate) fn key_hint_fit(pairs: &[HintPair], max_width: u16) -> Line<'static> {
    hint_fit_with(pairs, max_width, detect_glyph_set())
}

/// Build a tab row with one bracketed active label.
pub(crate) fn tab_header<T: Copy + Eq>(active: T, tabs: &[(T, &str)]) -> Line<'static> {
    tab_header_at(active, tabs, "  ")
}

/// Build a tab row whose first label starts at the given left margin.
///
/// The margin exists because a tab bar has to line up with the content under
/// it: a pane whose body is indented two columns wants the same indent here,
/// and a pane whose body starts at the left edge wants none. Taking it as a
/// parameter is what keeps both readable without each pane re-deriving the
/// spacing.
pub(crate) fn tab_header_at<T: Copy + Eq>(
    active: T,
    tabs: &[(T, &str)],
    margin: &'static str,
) -> Line<'static> {
    let mut spans = vec![Span::raw(margin)];
    for (index, (value, label)) in tabs.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw("  "));
        }
        let style = if *value == active {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::DarkGray)
        };
        let text = if *value == active {
            format!("[{label}]")
        } else {
            (*label).to_string()
        };
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

/// Draw a fixed block above a key row that keeps its place at the bottom. A
/// narrow terminal wraps the keys onto another row rather than dropping the
/// last of them, and a short one shortens the block instead of the key row.
///
/// The block scrolls when it is taller than the room it has, and the position
/// it is held at comes back through the same cell: a block that fits reads as
/// zero, so a downward key at the end of a short block leaves the next upward
/// key something to undo. The limit is what the paragraph's own wrap draws,
/// not a count of how many widths of text the block holds: a word-wrapped
/// line can take one row more than its columns divide into, and a limit short
/// by that row leaves the last line of the block out of reach.
///
/// The scroll hint belongs to the row only while there is something to scroll
/// to. A key named on a block that fits moves nothing, and a row that names it
/// there teaches the user a key that does not work.
pub(crate) fn block_with_keys(
    f: &mut Frame,
    area: Rect,
    body: Vec<Line<'static>>,
    keys: &[HintPair],
    scroll: &Cell<u16>,
) {
    let mut pairs = keys.to_vec();
    let mut keys_line = key_hint(&pairs);
    let mut keys_height = key_row_height(&keys_line, area);
    let room = area.height.saturating_sub(keys_height);
    if max_scroll_offset(&body, area.width, room) > 0 {
        pairs.insert(0, (KeyLabel::UpDown, ActionLabel::Scroll));
        keys_line = key_hint(&pairs);
        keys_height = key_row_height(&keys_line, area);
    }
    let keys_row = Paragraph::new(keys_line).wrap(Wrap { trim: false });
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(keys_height)])
        .split(area);
    let offset = scroll
        .get()
        .min(max_scroll_offset(&body, chunks[0].width, chunks[0].height));
    scroll.set(offset);
    f.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .scroll((offset, 0)),
        chunks[0],
    );
    f.render_widget(keys_row.style(Style::new().fg(Color::DarkGray)), chunks[1]);
}

/// The rows a key row occupies at this width, keeping at least two thirds of
/// the pane for what the keys act on. Every hint stays reachable in the common
/// case by wrapping; only a pane too short to hold both gives up a hint, and
/// the hints are ordered so the last to go is the one for leaving.
pub(crate) fn key_row_height(keys: &Line, area: Rect) -> u16 {
    let needed = line_columns(keys).div_ceil(usize::from(area.width.max(1)));
    needed.clamp(1, usize::from((area.height / 3).max(1))) as u16
}

/// How many terminal columns a line occupies. A wide glyph takes two columns,
/// so counting characters would promise rows the terminal clips.
fn line_columns(line: &Line) -> usize {
    line.spans.iter().map(|span| span.content.width()).sum()
}

#[cfg(test)]
mod tests;
