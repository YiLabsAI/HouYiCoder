//! Plain single-width text for TeX-ish math inside explicit delimiters.
//!
//! A reply that contains a formula such as $m \times n$ otherwise reaches the
//! terminal exactly as typed, backslash commands and braces included. The
//! pass is deliberately narrow: it only rewrites the inside of $...$, $$...$$,
//! \(...\) or \[...\], and only when that body carries a backslash, so a
//! currency amount, a path or a shell variable passes through unchanged.

use std::borrow::Cow;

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

/// Rewrite math spans in a line of prose. Returns the input untouched when it
/// carries no delimiter or no backslash inside one.
pub(super) fn to_ascii(text: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(start) = rest.find(['$', '\\']) {
        let Some((open, close)) = delimiter_at(&rest[start..]) else {
            out.push_str(&rest[..=start]);
            rest = &rest[start + 1..];
            continue;
        };
        let body_at = start + open.len();
        let Some(close_at) = rest[body_at..].find(close) else {
            break;
        };
        let body = &rest[body_at..body_at + close_at];
        out.push_str(&rest[..start]);
        if body.contains('\\') {
            // Delimiters go too: once the body is plain ASCII the two dollar
            // signs only take width the reader does not need. A word glued to
            // the span keeps a space on each side so it stays a word.
            let glued_before = out.chars().last().is_some_and(|ch| !ch.is_whitespace());
            let after = rest[body_at + close_at + close.len()..].chars().next();
            let glued_after = after.is_some_and(|ch| !ch.is_whitespace());
            if glued_before {
                out.push(' ');
            }
            out.push_str(&formula(body));
            if glued_after {
                out.push(' ');
            }
            changed = true;
        } else {
            out.push_str(&rest[start..body_at + close_at + close.len()]);
        }
        rest = &rest[body_at + close_at + close.len()..];
    }
    out.push_str(rest);
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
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
        if text.contains(command) {
            text = text.replace(command, plain);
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
