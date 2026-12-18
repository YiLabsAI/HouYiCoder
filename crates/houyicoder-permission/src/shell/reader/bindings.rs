//! Literal shell assignments that bind variables earlier in the same command,
//! resolved in source order for command text and for unquoted heredoc bodies.

use houyicoder_api::shell::heredoc::heredoc_starts;

/// Literal variable assignments before each heredoc operator, in source
/// order. A later assignment never rewrites text that appeared before it,
/// and heredoc body lines never bind a name.
pub(crate) fn heredoc_binding_snapshots(content: &str) -> Vec<Vec<(String, String)>> {
    let mut snapshots = Vec::new();
    let mut bindings: Vec<(String, String)> = Vec::new();
    let mut lines = content.lines().peekable();
    while let Some(line) = lines.next() {
        let starts = heredoc_starts(line);
        let segments = unquoted_segments(line).unwrap_or_default();
        let mut heredoc_prefix = Vec::new();
        for segment in segments {
            if segment.contains("<<") {
                if !starts.is_empty() {
                    let (prefix, _) = parse_leading_assignments(segment);
                    heredoc_prefix = prefix;
                }
                break;
            }
            let (parsed, whole) = parse_leading_assignments(segment);
            if whole {
                append_bindings(&mut bindings, parsed);
            }
        }
        if starts.is_empty() {
            continue;
        }
        let mut snapshot = bindings.clone();
        append_bindings(&mut snapshot, heredoc_prefix);
        for start in &starts {
            snapshots.push(snapshot.clone());
            for body_line in lines.by_ref() {
                let candidate = if start.tab_strip {
                    body_line.trim_start_matches('\t')
                } else {
                    body_line
                };
                if candidate == start.delim {
                    break;
                }
            }
        }
    }
    snapshots
}

/// Parse the literal assignments at the start of one segment and whether the
/// segment holds nothing after them. An assignment word that prefixes a
/// command does not persist to later segments.
fn parse_leading_assignments(segment: &str) -> (Vec<(String, String)>, bool) {
    let chars: Vec<char> = segment.chars().collect();
    let mut index = skip_whitespace(&chars, 0);
    if let Some(after) = declaration_keyword_end(&chars, index) {
        index = skip_whitespace(&chars, after);
    }
    let mut parsed = Vec::new();
    while index < chars.len() {
        let Some((end, name, value)) = literal_assignment_at(&chars, index) else {
            return (parsed, false);
        };
        if value.len() > 256 {
            return (parsed, false);
        }
        parsed.push((name, value));
        index = skip_whitespace(&chars, end);
    }
    (parsed, true)
}

fn append_bindings(target: &mut Vec<(String, String)>, pairs: Vec<(String, String)>) {
    for (name, value) in pairs {
        if target.len() < 32 {
            target.push((name, value));
        }
    }
}

/// Split a command line at unquoted command separators. An unterminated quote
/// yields None so a partial parse cannot bind a truncated value.
fn unquoted_segments(line: &str) -> Option<Vec<&str>> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        match quote {
            Some(open) => {
                if c == open {
                    quote = None;
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                } else if matches!(c, ';' | '&' | '|') {
                    segments.push(&line[start..index]);
                    start = index + c.len_utf8();
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    segments.push(&line[start..]);
    Some(segments)
}

fn skip_whitespace(chars: &[char], mut index: usize) -> usize {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    index
}

/// The index just after a leading declaration keyword and its whitespace
/// when the word at index is one of the declaration builtins.
fn declaration_keyword_end(chars: &[char], start: usize) -> Option<usize> {
    let mut end = start;
    while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
        end += 1;
    }
    let word: String = chars[start..end].iter().collect();
    if !matches!(word.as_str(), "export" | "declare" | "typeset" | "local") {
        return None;
    }
    if chars.get(end).is_none_or(|c| !c.is_whitespace()) {
        return None;
    }
    Some(end)
}

/// Substitute literal assignments into command text in source order. Quotes
/// and escapes are honored the way the shell reads command line words; a
/// binding only affects references that follow it.
pub(crate) fn substitute_in_order(text: &str) -> String {
    if !text.contains('$') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut bindings: Vec<(String, String)> = Vec::new();
    let mut segment_start = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        match quote {
            Some(open) => {
                if c == open {
                    quote = None;
                }
            }
            None => {
                if c == '\'' || c == '"' {
                    quote = Some(c);
                } else if matches!(c, ';' | '|' | '&' | '\n') {
                    let segment = &text[segment_start..index];
                    out.push_str(&substitute_segment(segment, &bindings));
                    out.push(c);
                    push_segment_bindings(segment, &mut bindings);
                    segment_start = index + c.len_utf8();
                }
            }
        }
    }
    if quote.is_some() {
        return text.to_string();
    }
    let segment = &text[segment_start..];
    out.push_str(&substitute_segment(segment, &bindings));
    out
}

/// Replace references to prior bindings inside one simple command. A command
/// prefix assignment does not bind a name for the arguments of the same
/// command, so bindings are never collected here.
fn substitute_segment(segment: &str, bindings: &[(String, String)]) -> String {
    if bindings.is_empty() || !segment.contains('$') {
        return segment.to_string();
    }
    let chars: Vec<char> = segment.chars().collect();
    let mut out = String::with_capacity(segment.len());
    let mut index = 0;
    let mut in_single = false;
    let mut in_double = false;
    while index < chars.len() {
        let c = chars[index];
        if c == '\\' && !in_single {
            out.push(c);
            if let Some(&next) = chars.get(index + 1) {
                out.push(next);
            }
            index += 2;
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            out.push(c);
            index += 1;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            out.push(c);
            index += 1;
            continue;
        }
        if c == '$' && !in_single {
            let (name, consumed) = variable_reference(&chars, index + 1);
            if !name.is_empty()
                && let Some((_, value)) = bindings.iter().rev().find(|(key, _)| *key == name)
                && safe_substitution(value)
            {
                out.push_str(value);
                index += 1 + consumed;
                continue;
            }
        }
        out.push(c);
        index += 1;
    }
    out
}

/// A substituted value may only splice in characters that mean the same thing
/// unquoted, so a value carrying quotes or shell syntax stays unexpanded and
/// the scan treats the variable as dynamic.
fn safe_substitution(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '.' | '/' | ':' | '=' | '@' | ',' | '+')
        })
}

/// Record the bindings a segment leaves for later segments: an assignment-only
/// segment, or a declaration builtin whose whole body is literal assignments.
fn push_segment_bindings(segment: &str, bindings: &mut Vec<(String, String)>) {
    let (parsed, whole) = parse_leading_assignments(segment);
    if whole {
        append_bindings(bindings, parsed);
    }
}

/// Substitute the bindings that existed before an unquoted heredoc body; a
/// heredoc expands references even inside quote characters.
pub(crate) fn substitute_body(text: &str, bindings: &[(String, String)]) -> String {
    if bindings.is_empty() || !text.contains('$') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '\\' {
            out.push(c);
            if let Some(&next) = chars.get(index + 1) {
                out.push(next);
            }
            index += 2;
            continue;
        }
        if c == '$' {
            let (name, consumed) = variable_reference(&chars, index + 1);
            if !name.is_empty()
                && let Some((_, value)) = bindings.iter().rev().find(|(key, _)| *key == name)
            {
                out.push_str(value);
                index += 1 + consumed;
                continue;
            }
        }
        out.push(c);
        index += 1;
    }
    out
}

/// Parse a literal NAME=VALUE assignment starting at index, returning the
/// end index and the decoded name and value. A dynamic value or an
/// unterminated quote yields None.
fn literal_assignment_at(chars: &[char], start: usize) -> Option<(usize, String, String)> {
    let mut index = start;
    while index < chars.len() && (chars[index].is_ascii_alphanumeric() || chars[index] == '_') {
        index += 1;
    }
    let name: String = chars[start..index].iter().collect();
    if !is_identifier(&name) || chars.get(index) != Some(&'=') {
        return None;
    }
    index += 1;
    let value;
    let value_end;
    if matches!(chars.get(index), Some('\'' | '"')) {
        let quote = chars[index];
        index += 1;
        let inner_start = index;
        while index < chars.len() && chars[index] != quote {
            index += 1;
        }
        if index >= chars.len() {
            return None;
        }
        let inner: String = chars[inner_start..index].iter().collect();
        value_end = index + 1;
        if inner.contains('$') || inner.contains('`') {
            return None;
        }
        value = inner;
    } else {
        let value_start = index;
        while index < chars.len()
            && !chars[index].is_whitespace()
            && !matches!(chars[index], ';' | '|' | '&' | ')' | '<' | '>' | '(' | '`')
        {
            index += 1;
        }
        value_end = index;
        let raw: String = chars[value_start..value_end].iter().collect();
        if raw.contains('$') || raw.contains('`') || raw.contains('"') || raw.contains('\'') {
            return None;
        }
        value = raw;
    }
    if let Some(&next) = chars.get(value_end)
        && !next.is_whitespace()
        && !matches!(next, ';' | '|' | '&' | ')' | '\n')
    {
        return None;
    }
    Some((value_end, name, value))
}

fn is_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.chars().enumerate().all(|(index, c)| {
            if index == 0 {
                c.is_ascii_alphabetic() || c == '_'
            } else {
                c.is_ascii_alphanumeric() || c == '_'
            }
        })
}

/// The variable name a dollar sign introduces and the characters it spans,
/// for both the braced and the bare spelling.
fn variable_reference(chars: &[char], at: usize) -> (String, usize) {
    if chars.get(at) == Some(&'{') {
        let mut end = at + 1;
        while end < chars.len() && chars[end] != '}' {
            end += 1;
        }
        if end < chars.len()
            && end > at + 1
            && is_identifier(&chars[at + 1..end].iter().collect::<String>())
        {
            let name = chars[at + 1..end].iter().collect();
            return (name, end - at + 1);
        }
        return (String::new(), 0);
    }
    let mut end = at;
    while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
        end += 1;
    }
    let name: String = chars[at..end].iter().collect();
    if is_identifier(&name) {
        (name, end - at)
    } else {
        (String::new(), 0)
    }
}
