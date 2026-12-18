use super::*;

fn line_text(line: &Line) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

#[test]
fn test_tab_header() {
    let line = tab_header(1, &[(0, "First"), (1, "Second")]);
    assert_eq!(line_text(&line), "  First  [Second]");
}

/// The hint line renders key then action with the dot separator, with no
/// stray "to" between them.
#[test]
fn test_hint_pairs() {
    let pairs = [
        (KeyLabel::UpDown, ActionLabel::Select),
        (KeyLabel::Enter, ActionLabel::Open),
        (KeyLabel::Esc, ActionLabel::Close),
    ];
    let line = hint_line_with(&pairs, GlyphSet::Safe);
    assert!(line.spans.len() >= 6, "3 pairs x 2 spans + 2 separators");
    assert_eq!(line_text(&line), "Up/Down select · Enter open · Esc close");
    assert!(!line_text(&line).contains(" to "));
}

/// The arrow labels follow the glyph grade: ASCII in Safe, arrows elsewhere.
#[test]
fn test_hint_arrow_glyphs() {
    let pairs = [
        (KeyLabel::UpDown, ActionLabel::Select),
        (KeyLabel::LeftRight, ActionLabel::Adjust),
    ];
    assert_eq!(
        line_text(&hint_line_with(&pairs, GlyphSet::Safe)),
        "Up/Down select · Left/Right adjust"
    );
    let rich = line_text(&hint_line_with(&pairs, GlyphSet::Rich));
    assert_eq!(rich, "↑↓ select · ←→ adjust");
    let tab_pairs = [(KeyLabel::TabLeftRight, ActionLabel::SwitchTab)];
    assert_eq!(
        line_text(&hint_line_with(&tab_pairs, GlyphSet::Safe)),
        "Tab/Left/Right switch tab"
    );
    assert_eq!(
        line_text(&hint_line_with(&tab_pairs, GlyphSet::Rich)),
        "Tab/←→ switch tab"
    );
}

#[test]
fn test_hint_single() {
    let line = hint_line_with(&[(KeyLabel::Esc, ActionLabel::Back)], GlyphSet::Safe);
    assert_eq!(line.spans.len(), 2, "one key + one action");
    assert_eq!(line_text(&line), "Esc back");
}

#[test]
fn test_hint_empty() {
    let line = key_hint(&[]);
    assert!(line.spans.is_empty(), "no pairs = empty line");
}

/// A narrow width drops whole pairs from the tail, never a key or action
/// word, and keeps every pair that fits with the separator included.
#[test]
fn test_hint_fit_drops_pairs() {
    let pairs = [
        (KeyLabel::UpDown, ActionLabel::Select),
        (KeyLabel::Enter, ActionLabel::Open),
        (KeyLabel::Esc, ActionLabel::Close),
    ];
    let two = hint_fit_with(&pairs, 27, GlyphSet::Safe);
    assert_eq!(line_text(&two), "Up/Down select · Enter open");
    let one = hint_fit_with(&pairs, 26, GlyphSet::Safe);
    assert_eq!(line_text(&one), "Up/Down select");
    let none = hint_fit_with(&pairs, 5, GlyphSet::Safe);
    assert!(none.spans.is_empty());
}

/// The width budget counts columns, so an arrow bearing key fits the same
/// grade-aware measurement its rendered text occupies.
#[test]
fn test_hint_fit_counts_columns() {
    let pairs = [
        (KeyLabel::UpDown, ActionLabel::Select),
        (KeyLabel::Esc, ActionLabel::Close),
    ];
    let narrow = hint_fit_with(&pairs, 8, GlyphSet::Rich);
    assert!(
        narrow.spans.is_empty(),
        "arrows plus words exceed eight columns"
    );
    let wide = hint_fit_with(&pairs, 30, GlyphSet::Rich);
    assert_eq!(line_text(&wide), "↑↓ select · Esc close");
}

/// A helper that callers embed in a title reads the same key-action text.
#[test]
fn test_hint_text_single() {
    let pairs = [(KeyLabel::Char('b'), ActionLabel::Keep)];
    let text = pair_text(pairs[0], GlyphSet::Safe);
    assert_eq!(text, "b keep");
}

/// A wide glyph occupies two terminal columns, so a line of two of them takes
/// more width than the characters it has.
#[test]
fn test_line_measures_columns() {
    let line = Line::from("笔记");
    assert_eq!(line_columns(&line), 4);
    assert_eq!(line_columns(&Line::from("ab")), 2);
}
