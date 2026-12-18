//! Rendering one conversation search answer: match snippets, turn rows, and
//! the bounded text windows they carry.

use crate::agent::model_window::span_for_lowercase_offsets;

use super::{SearchMatch, TurnRange, TurnRow};

/// Characters of one turn row the listing shows.
const TURN_ROW_CHARS: usize = 1000;

/// Most characters one row returns when the request names a text window.
const MAX_TURN_WINDOW_CHARS: usize = 8000;

/// The first limit characters of a text, with a note when it was cut.
fn cut_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push_str("... (truncated)");
    out
}

/// Text one turn row shows, with a note naming the shown range and next offset.
pub(super) fn turn_row_text(text: &str, range: &TurnRange) -> String {
    if range.offset.is_none() && range.len.is_none() {
        return cut_chars(text, TURN_ROW_CHARS);
    }
    let total = text.chars().count();
    let start = range.offset.unwrap_or(0).min(total);
    let limit = range
        .len
        .unwrap_or(MAX_TURN_WINDOW_CHARS)
        .clamp(1, MAX_TURN_WINDOW_CHARS);
    let end = (start + limit).min(total);
    let mut out: String = text.chars().skip(start).take(end - start).collect();
    if start > 0 || end < total {
        let note = if end < total {
            format!("continue with offset {end}")
        } else {
            "end of text".to_string()
        };
        out.push_str(&format!(
            "\n... (showing characters {start} to {end} of {total}; {note})"
        ));
    }
    out
}

/// A snippet around the first hit of the query, with ellipsis when the match
/// is not at the text boundary. None when the text does not contain the query,
/// so the hit and its window are decided from one lowercase copy rather than
/// two that could disagree. The offsets come from that copy, so they are
/// mapped back to the text being cut, and the window edges are pulled to a
/// char boundary, because an offset from the copy or a fixed byte window
/// lands inside a multi-byte char often enough to be the common case.
pub(super) fn snippet_window(text: &str, query_lower: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let pos = lower.find(query_lower)?;
    let (hit_start, hit_end) = span_for_lowercase_offsets(text, pos, pos + query_lower.len());
    let start = text.floor_char_boundary(hit_start.saturating_sub(50));
    let end = text.ceil_char_boundary((hit_end + 50).min(text.len()));
    let mut snippet = text[start..end].to_string();
    if start > 0 {
        snippet = format!("...{snippet}");
    }
    if end < text.len() {
        snippet = format!("{snippet}...");
    }
    Some(snippet)
}

/// Render up to 10 search matches, with a tail count when truncated. The
/// folded-matches count reports how many hits landed in compacted detail.
pub(super) fn format_search_results(
    query: &str,
    matches: &[SearchMatch],
    folded_matches: usize,
    dropped: usize,
    unread: bool,
) -> String {
    if matches.is_empty() && dropped == 0 {
        // A walk that passed over bytes cannot report that nothing matches;
        // it can only report what it read.
        if unread {
            return format!(
                "## Search Results\n\nNo match for '{query}' in the records the walk could read.\n"
            );
        }
        return format!("## Search Results\n\nNo results found for '{query}'.\n");
    }
    let mut out = format!(
        "## Search Results for '{query}'\n\nFound {} matches",
        matches.len() + dropped
    );
    if folded_matches > 0 {
        out.push_str(&format!(" ({folded_matches} in compacted detail)"));
    }
    out.push_str(":\n\n");
    for m in matches.iter().take(10) {
        out.push_str(&format!("**[{}] {}:**\n{}\n\n", m.index, m.role, m.snippet));
    }
    let more = matches.len().saturating_sub(10) + dropped;
    if more > 0 {
        out.push_str(&format!("... and {more} more results\n"));
    }
    out
}

/// Render the turn rows one range collected. Each row carries a body, so a
/// text-less event never reaches the listing as a heading over nothing.
pub(super) fn format_turn_rows(range: &TurnRange, rows: &[TurnRow], dropped: usize) -> String {
    if rows.is_empty() && dropped == 0 {
        return format!(
            "## Turns {}-{}\n\nNo events in that range.\n",
            range.start, range.end
        );
    }
    let mut out = format!("## Turns {}-{}\n\n", range.start, range.end);
    for row in rows {
        out.push_str(&format!("**[{}] {}:**\n", row.index, row.role));
        out.push_str(&row.text);
        out.push('\n');
        out.push('\n');
    }
    if dropped > 0 {
        out.push_str(&format!("... and {dropped} more events in that range\n"));
    }
    out
}

/// Render conversation statistics: total events, text-bearing events, folded
/// count, and whether a summary exists.
pub(super) fn format_stats(
    events: usize,
    text_events: usize,
    folded: usize,
    has_summary: bool,
) -> String {
    format!(
        "## Conversation Stats\n\n\
         - Total events: {events}\n\
         - Text-bearing events: {text_events}\n\
         - Folded (compacted) events: {folded}\n\
         - Has summary: {has_summary}\n\n"
    )
}
