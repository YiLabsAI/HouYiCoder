use super::*;

fn joined(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// A heading appears once per section, counts the rows under it, and sits
/// above them; the line the cursor stands on is the row, never the heading.
#[test]
fn test_section_list_counts() {
    let sections = ["Running", "Running", "Ended"];
    let (lines, selected) = section_list_body(&sections, 0, |index, spans| {
        spans.push(Span::raw(format!("row {index}")));
    });
    let text: Vec<String> = lines.iter().map(joined).collect();
    assert_eq!(
        text,
        vec![
            "  Running (2)",
            "\u{25b6} row 0",
            "  row 1",
            "  Ended (1)",
            "  row 2",
        ]
    );
    assert_eq!(lines[0].spans[0].style.fg, Some(Color::Cyan));
    assert_eq!(selected, 1, "the cursor line is the row, not the heading");
}

/// A cursor past the list settles on the last row, so the marker and the line
/// the caller scrolls to always name the same row.
#[test]
fn test_section_list_clamps_cursor() {
    let sections = ["Running", "Ended"];
    let (lines, selected) = section_list_body(&sections, 9, |_, spans| {
        spans.push(Span::raw("row"));
    });
    assert_eq!(selected, lines.len() - 1);
    assert!(
        joined(&lines[selected]).starts_with("\u{25b6}"),
        "the clamped cursor marks the last row"
    );
}
