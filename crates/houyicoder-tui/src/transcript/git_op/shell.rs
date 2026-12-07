//! Shell segment splitting and quote-aware tokenization for git and gh commands.

use super::PrAction;

/// One tokenized command segment. Tokenizes once so the git subcommand,
/// its arguments, and the gh pr action all share a single pass.
pub(super) struct ParsedSegment {
    words: Vec<String>,
    /// Index of the first word past leading environment-variable
    /// assignments. The program name sits here.
    cmd_idx: usize,
    /// Index of the git subcommand, if the program is git.
    sub_idx: Option<usize>,
}

impl ParsedSegment {
    pub(super) fn new(segment: &str) -> Self {
        let words = tokenize_segment(segment);
        let mut cmd_idx = 0;
        while cmd_idx < words.len()
            && words[cmd_idx].contains('=')
            && !words[cmd_idx].starts_with('-')
        {
            cmd_idx += 1;
        }
        let sub_idx = if program_name(words.get(cmd_idx)) == Some("git") {
            git_subcommand_index(&words, cmd_idx + 1)
        } else {
            None
        };
        Self {
            words,
            cmd_idx,
            sub_idx,
        }
    }

    /// The git subcommand, or None when the segment is not a git command.
    pub(super) fn git_subcommand(&self) -> Option<&str> {
        self.sub_idx
            .and_then(|i| self.words.get(i))
            .map(|s| s.as_str())
    }

    /// The arguments after the git subcommand, for flag checks like
    /// --amend. Empty when the segment is not a git command.
    pub(super) fn git_args(&self) -> &[String] {
        match self.sub_idx {
            Some(i) if i + 1 < self.words.len() => &self.words[i + 1..],
            _ => &[],
        }
    }

    /// The gh pr action, or None when the segment is not a gh pr call.
    pub(super) fn gh_pr_action(&self) -> Option<PrAction> {
        if program_name(self.words.get(self.cmd_idx)) != Some("gh") {
            return None;
        }
        let sub = self.words.get(self.cmd_idx + 1)?;
        if sub != "pr" {
            return None;
        }
        match self.words.get(self.cmd_idx + 2)?.as_str() {
            "create" => Some(PrAction::Created),
            "edit" => Some(PrAction::Edited),
            "merge" => Some(PrAction::Merged),
            "comment" => Some(PrAction::Commented),
            "close" => Some(PrAction::Closed),
            "ready" => Some(PrAction::Ready),
            _ => None,
        }
    }
}

/// The program name from a word, with path prefix and .exe suffix
/// stripped. Handles both forward and backslash path separators and
/// case-insensitive .exe.
fn program_name(word: Option<&String>) -> Option<&str> {
    let w = word?;
    let stripped = w.rsplit(['/', '\\']).next().unwrap_or(w);
    let stripped = stripped
        .strip_suffix(".exe")
        .or_else(|| stripped.strip_suffix(".EXE"))
        .unwrap_or(stripped);
    Some(stripped)
}

/// The index of the first non-flag word past cmd_idx, skipping git global
/// options that take a value.
fn git_subcommand_index(words: &[String], mut idx: usize) -> Option<usize> {
    while idx < words.len() {
        let arg = &words[idx];
        if !arg.starts_with('-') {
            return Some(idx);
        }
        idx += if matches!(
            arg.as_str(),
            "-C" | "-c" | "--exec-path" | "--git-dir" | "--namespace" | "--work-tree"
        ) {
            2
        } else {
            1
        };
    }
    None
}

/// Split a command string into segments at shell separators, respecting
/// single and double quotes, backslash escapes, hash comments, and shell
/// redirection operators so a separator inside a quoted string or a
/// redirection like 2>&1 does not split.
pub(super) fn split_command_segments(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut segs = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    // True when the previous non-quote char was whitespace or a separator,
    // so a hash at this position starts a comment.
    let mut at_word_start = true;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' => {
                i = (i + 2).min(bytes.len());
                at_word_start = false;
            }
            b'\'' => {
                in_single = true;
                at_word_start = false;
                i += 1;
            }
            b'"' => {
                in_double = true;
                at_word_start = false;
                i += 1;
            }
            b'#' if at_word_start => {
                if i > start {
                    segs.push(&command[start..i]);
                }
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                start = i;
                at_word_start = true;
            }
            b'&' => {
                // A redirect operator (2>&1, >&2, &>) is not a separator.
                let prev = i.checked_sub(1).map(|p| bytes[p]);
                let next = bytes.get(i + 1).copied();
                if prev == Some(b'>') || next == Some(b'>') {
                    i += 1;
                    at_word_start = false;
                    continue;
                }
                if i > start {
                    segs.push(&command[start..i]);
                }
                if next == Some(b'&') {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
                at_word_start = true;
            }
            b'|' | b';' | b'\n' | b'(' | b')' | b'{' | b'}' => {
                if i > start {
                    segs.push(&command[start..i]);
                }
                if i + 1 < bytes.len() && bytes[i + 1] == b {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
                at_word_start = true;
            }
            c if c.is_ascii_whitespace() => {
                at_word_start = true;
                i += 1;
            }
            _ => {
                at_word_start = false;
                i += 1;
            }
        }
    }
    if i > start {
        segs.push(&command[start..i]);
    }
    segs
}

/// Quote-aware whitespace tokenizer for one command segment.
pub(super) fn tokenize_segment(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = segment.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            in_word = true;
            continue;
        }
        if in_double {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else if c == '"' {
                in_double = false;
            } else {
                cur.push(c);
            }
            in_word = true;
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                in_word = true;
            }
            '"' => {
                in_double = true;
                in_word = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    in_word = true;
                }
            }
            c if c.is_ascii_whitespace() => {
                if in_word {
                    out.push(cur.clone());
                    cur.clear();
                    in_word = false;
                }
            }
            other => {
                cur.push(other);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}
