//! Plain single-width text for TeX-ish math inside explicit delimiters.
//!
//! A reply that contains a formula such as $m \times n$ otherwise reaches the
//! terminal exactly as typed, backslash commands and braces included. The
//! pass is deliberately narrow: it only rewrites the inside of $...$, $$...$$,
//! \(...\) or \[...\], and only when that body carries a backslash, so a
//! currency amount, a path or a shell variable passes through unchanged.

use std::borrow::Cow;

use super::normalize::{closes_fence, fence_marker};

/// Known commands, longest first so a prefix never shadows a longer name
/// (the alternatives are tried in order and the first match wins).
const COMMANDS: &[(&str, &str)] = &[
    ("\\rightarrow", " -> "),
    ("\\varnothing", "none"),
    ("\\ldots", " ... "),
    ("\\times", " * "),
    ("\\infty", "inf"),
    ("\\cdot", " * "),
    ("\\dots", " ... "),
    ("\\prod", "prod"),
    ("\\quad", " "),
    ("\\leq", " <= "),
    ("\\geq", " >= "),
    ("\\neq", " != "),
    ("\\sum", "sum"),
    ("\\left", ""),
    ("\\right", ""),
    ("\\le", " <= "),
    ("\\ge", " >= "),
    ("\\ne", " != "),
    ("\\pm", " +- "),
    ("\\to", " -> "),
    ("\\,", " "),
    ("\\;", " "),
    ("\\!", ""),
];

/// Normalize math formulas across markdown prose before parsing. Fenced code
/// blocks are preserved verbatim so code containing formulas stays whole.
pub(super) fn normalize_math(doc: &str) -> Cow<'_, str> {
    if !doc.contains(['$', '\\']) {
        return Cow::Borrowed(doc);
    }
    let mut out = String::with_capacity(doc.len());
    let mut fence: Option<(char, usize)> = None;
    let mut changed = false;
    for line in doc.split_inclusive('\n') {
        if let Some((marker, length)) = fence {
            if closes_fence(line, marker, length) {
                fence = None;
            }
            out.push_str(line);
            continue;
        }
        if let Some((marker, length)) = fence_marker(line) {
            fence = Some((marker, length));
            out.push_str(line);
            continue;
        }
        let normalized = to_ascii(line);
        if let Cow::Owned(_) = normalized {
            changed = true;
        }
        out.push_str(normalized.as_ref());
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(doc)
    }
}

/// Rewrite math spans in a line of prose. Returns the input untouched when it
/// carries no delimiter or no known math command inside one.
pub(super) fn to_ascii(text: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(start) = rest.find(['$', '\\', '`']) {
        if rest.as_bytes()[start] == b'`' {
            let run = rest[start..].chars().take_while(|&c| c == '`').count();
            if let Some(close_pos) = rest[start + run..].find(&rest[start..start + run]) {
                let end = start + run + close_pos + run;
                out.push_str(&rest[..end]);
                rest = &rest[end..];
            } else {
                out.push_str(&rest[..=start]);
                rest = &rest[start + 1..];
            }
            continue;
        }
        let Some((open, close)) = delimiter_at(&rest[start..]) else {
            out.push_str(&rest[..=start]);
            rest = &rest[start + 1..];
            continue;
        };
        let body_at = start + open.len();
        let Some(close_at) = rest[body_at..].find(close) else {
            out.push_str(&rest[..body_at]);
            rest = &rest[body_at..];
            continue;
        };
        let body = &rest[body_at..body_at + close_at];
        let after_pos = body_at + close_at + close.len();
        let after = rest[after_pos..].chars().next();
        if !valid_math_span(open, body, after) {
            // Advance past the opening delimiter only: the closing mark may
            // actually open a real formula later on the same line (e.g. "$5 and $m \times n$").
            out.push_str(&rest[..body_at]);
            rest = &rest[body_at..];
            continue;
        }
        out.push_str(&rest[..start]);
        // Delimiters go too: once the body is plain ASCII the two dollar
        // signs only take width the reader does not need. A word glued to
        // the span keeps a space on each side so it stays a word.
        let glued_before = out.chars().last().is_some_and(|ch| !ch.is_whitespace());
        let glued_after = after.is_some_and(|ch| !ch.is_whitespace());
        if glued_before {
            out.push(' ');
        }
        out.push_str(&formula(body));
        if glued_after {
            out.push(' ');
        }
        changed = true;
        rest = &rest[after_pos..];
    }
    out.push_str(rest);
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// Whether a delimited span is a TeX math expression rather than a shell
/// variable, currency pair, or table cell boundary.
fn valid_math_span(open: &str, body: &str, after: Option<char>) -> bool {
    if body.is_empty() || body.contains('\n') {
        return false;
    }
    if open == "$"
        && (body.starts_with(char::is_whitespace)
            || body.ends_with(char::is_whitespace)
            || body.contains('|')
            || after.is_some_and(|ch| ch.is_ascii_digit()))
    {
        return false;
    }
    contains_known_command(body)
}

/// True when body carries at least one alphabetic math command (not mere
/// punctuation escapes) with a non-alphabetic boundary.
fn contains_known_command(body: &str) -> bool {
    if has_brace_command(body, "\\frac", 2) || has_brace_command(body, "\\sqrt", 1) {
        return true;
    }
    COMMANDS
        .iter()
        .filter(|(command, _)| {
            command
                .bytes()
                .last()
                .is_some_and(|b| b.is_ascii_alphabetic())
        })
        .any(|(command, _)| find_command(body, command).is_some())
}

fn has_brace_command(body: &str, head: &str, arity: usize) -> bool {
    let mut rest = body;
    while let Some(pos) = rest.find(head) {
        let mut cursor = pos + head.len();
        let mut ok = true;
        for _ in 0..arity {
            let Some((_, next)) = brace_body(rest, cursor) else {
                ok = false;
                break;
            };
            cursor = next;
        }
        if ok {
            return true;
        }
        rest = &rest[pos + head.len()..];
    }
    false
}

/// Find the first occurrence of command respecting an alphabetic word boundary
/// when the command ends in an ASCII letter (so \to never matches \top).
fn find_command(text: &str, command: &str) -> Option<usize> {
    let letter_end = command
        .bytes()
        .last()
        .is_some_and(|b| b.is_ascii_alphabetic());
    let mut offset = 0usize;
    while let Some(pos) = text[offset..].find(command) {
        let abs = offset + pos;
        let end = abs + command.len();
        let boundary_ok = !letter_end
            || !text[end..]
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic());
        if boundary_ok {
            return Some(abs);
        }
        offset = end;
    }
    None
}

fn replace_command(text: &str, command: &str, plain: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = find_command(rest, command) {
        out.push_str(&rest[..pos]);
        out.push_str(plain);
        rest = &rest[pos + command.len()..];
    }
    out.push_str(rest);
    out
}

/// The delimiter pair starting at the head of text, longest first so $$ wins
/// over $.
fn delimiter_at(text: &str) -> Option<(&'static str, &'static str)> {
    if text.starts_with("$$") {
        Some(("$$", "$$"))
    } else if text.starts_with('$') {
        Some(("$", "$"))
    } else if text.starts_with("\\(") {
        Some(("\\(", "\\)"))
    } else if text.starts_with("\\[") {
        Some(("\\[", "\\]"))
    } else {
        None
    }
}

/// Map one formula body: fractions and roots first (their braces carry
/// structure), then the command table, then the grouping braces that only
/// existed to hold a single token.
pub(super) fn formula(body: &str) -> String {
    let mut text = expand_pair(body, "\\frac", |num, den| format!("{num}/{den}"));
    text = expand_single(&text, "\\sqrt", |arg| format!("sqrt({arg})"));
    for (command, plain) in COMMANDS {
        if find_command(&text, command).is_some() {
            text = replace_command(&text, command, plain);
        }
    }
    let out: String = text.chars().filter(|ch| *ch != '{' && *ch != '}').collect();
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Rewrite every occurrence of a two-brace command such as \frac{a}{b}. One
/// whose braces do not follow is left in place for the plain replace pass.
fn expand_pair(text: &str, head: &str, build: impl Fn(&str, &str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(head) {
        let body_at = pos + head.len();
        let Some((first, after_first)) = brace_body(rest, body_at) else {
            out.push_str(&rest[..body_at]);
            rest = &rest[body_at..];
            continue;
        };
        let Some((second, after_second)) = brace_body(rest, after_first) else {
            out.push_str(&rest[..body_at]);
            rest = &rest[body_at..];
            continue;
        };
        out.push_str(&rest[..pos]);
        out.push_str(&build(first, second));
        rest = &rest[after_second..];
    }
    out.push_str(rest);
    out
}

/// Rewrite every occurrence of a one-brace command such as \sqrt{x}.
fn expand_single(text: &str, head: &str, build: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(head) {
        let body_at = pos + head.len();
        let Some((arg, after)) = brace_body(rest, body_at) else {
            out.push_str(&rest[..body_at]);
            rest = &rest[body_at..];
            continue;
        };
        out.push_str(&rest[..pos]);
        out.push_str(&build(arg));
        rest = &rest[after..];
    }
    out.push_str(rest);
    out
}

/// The braced body at open and the index just past its closing brace.
fn brace_body(text: &str, open: usize) -> Option<(&str, usize)> {
    let rest = text.get(open..)?;
    if !rest.starts_with('{') {
        return None;
    }
    let close = rest.find('}')?;
    Some((&rest[1..close], open + close + 1))
}

#[cfg(test)]
mod tests;
