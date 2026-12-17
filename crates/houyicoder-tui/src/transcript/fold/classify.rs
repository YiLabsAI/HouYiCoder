//! Bucket classification for one bash command, by splitting it into its
//! top-level sub-commands and checking each one against a fixed allowlist.

/// The single bucket a bash command falls into: one bucket is chosen for the
/// whole command only when every non-neutral segment is a search, list, or
/// read command; any other segment makes the command generic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BashKind {
    Search,
    Read,
    List,
    Bash,
}

const SEARCH_TOKENS: &[&str] = &[
    "grep", "rg", "ag", "ack", "fgrep", "egrep", "find", "fd", "locate", "which", "whereis",
];
const LIST_TOKENS: &[&str] = &["ls", "tree", "du", "df"];
const READ_TOKENS: &[&str] = &[
    "cat", "head", "tail", "less", "more", "bat", "wc", "stat", "file", "strings", "jq", "awk",
    "cut", "sort", "uniq", "tr", "column",
];
const NEUTRAL_TOKENS: &[&str] = &["echo", "printf", "true", "false", ":", "pwd", "cd"];

/// Classify one bash command into a single bucket.
///
/// Every non-neutral sub-command must be a search, list, or read command; a
/// command with any other sub-command (a build, a git write, an interpreter
/// heredoc) falls into the generic bucket so its summary line never claims a
/// read or a search that did not happen.
pub(crate) fn classify_bash(command: &str) -> BashKind {
    let Some(segments) = split_segments(command) else {
        return BashKind::Bash;
    };
    let mut search = false;
    let mut list = false;
    let mut read = false;
    let mut seen = false;
    for segment in segments {
        let Some(cmd) = leading_command(segment) else {
            continue;
        };
        if NEUTRAL_TOKENS.contains(&cmd.as_str()) {
            continue;
        }
        seen = true;
        if !segment_safe(segment, &cmd) {
            return BashKind::Bash;
        }
        if SEARCH_TOKENS.contains(&cmd.as_str()) {
            search = true;
        } else if LIST_TOKENS.contains(&cmd.as_str()) {
            list = true;
        } else if READ_TOKENS.contains(&cmd.as_str()) {
            read = true;
        } else {
            return BashKind::Bash;
        }
    }
    if !seen {
        return BashKind::Bash;
    }
    if search {
        BashKind::Search
    } else if list {
        BashKind::List
    } else if read {
        BashKind::Read
    } else {
        BashKind::Bash
    }
}

/// Split the command on top-level &&, ||, ;, and |. Returns None for
/// commands whose effect the summary cannot judge: heredocs, command
/// substitution, unclosed quotes, newlines outside quotes, and output
/// redirections other than to the null device or a descriptor.
fn split_segments(command: &str) -> Option<Vec<&str>> {
    if command.contains("<<")
        || command.contains("$(")
        || command.contains("<(")
        || command.contains(">(")
        || command.contains('`')
    {
        return None;
    }
    let bytes = command.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let byte = bytes[i];
        if let Some(q) = quote {
            if byte == b'\\' && q != b'\'' {
                i += 2;
                continue;
            }
            if byte == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match byte {
            b'\'' | b'"' => {
                quote = Some(byte);
                i += 1;
            }
            b'\\' => i += 2,
            b'\n' => return None,
            b'>' => {
                let mut j = i + 1;
                if j < bytes.len() && bytes[j] == b'>' {
                    j += 1;
                }
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'&' {
                    i = j + 1;
                    continue;
                }
                let rest = &command[j..];
                let end = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '>'))
                    .unwrap_or(rest.len());
                if &rest[..end] != "/dev/null" {
                    return None;
                }
                i = j + end;
            }
            b'&' => {
                segments.push(&command[start..i]);
                i += if i + 1 < bytes.len() && bytes[i + 1] == b'&' {
                    2
                } else {
                    1
                };
                start = i;
            }
            b'|' => {
                segments.push(&command[start..i]);
                i += if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                    2
                } else {
                    1
                };
                start = i;
            }
            b';' => {
                segments.push(&command[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    if quote.is_some() {
        return None;
    }
    segments.push(&command[start..]);
    Some(segments)
}

/// Reject allowlisted commands whose flags turn them into writers or
/// executors: find with execution or output flags, sort writing to a file,
/// and awk programs that redirect or pipe their own output.
fn segment_safe(segment: &str, cmd: &str) -> bool {
    if cmd == "find" {
        let mut rest = segment;
        let mut first = true;
        while let Some((word, tail)) = take_word(rest) {
            rest = tail;
            if first {
                first = false;
                continue;
            }
            if matches!(
                word.as_str(),
                "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fls"
            ) || word.starts_with("-fprint")
            {
                return false;
            }
        }
    }
    if cmd == "sort" {
        let mut rest = segment;
        let mut first = true;
        while let Some((word, tail)) = take_word(rest) {
            rest = tail;
            if first {
                first = false;
                continue;
            }
            if word == "-o"
                || word.starts_with("--output")
                || (word.starts_with('-') && !word.starts_with("--") && word[1..].contains('o'))
            {
                return false;
            }
        }
    }
    if cmd == "awk" && (segment.contains('>') || segment.contains('|')) {
        return false;
    }
    true
}

/// The command word of one segment, after stripping leading environment
/// assignments and the command/env wrapper words.
fn leading_command(segment: &str) -> Option<String> {
    let mut rest = segment;
    loop {
        let (word, tail) = take_word(rest)?;
        if is_assignment(&word) || word == "command" || word == "env" {
            rest = tail;
            continue;
        }
        return Some(word);
    }
}

/// Take the first word of text, honouring quotes and backslash escapes.
fn take_word(text: &str) -> Option<(String, &str)> {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut chars = trimmed.char_indices();
    let mut end = trimmed.len();
    let mut quote: Option<char> = None;
    while let Some((i, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some((_, escaped)) = chars.next() {
                    out.push(escaped);
                }
            } else {
                out.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '\\' => {
                if let Some((_, escaped)) = chars.next() {
                    out.push(escaped);
                }
            }
            c if c.is_whitespace() => {
                end = i;
                break;
            }
            c => out.push(c),
        }
    }
    Some((out, &trimmed[end..]))
}

/// Whether a word is a shell variable assignment such as LC_ALL=C.
fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
