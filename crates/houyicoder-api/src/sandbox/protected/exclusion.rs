//! The exclusion arguments a copy or pathspec command names to leave a path
//! alone. A protected path that appears only as an exclusion is not the one
//! the command touches, so it must not read as a write target.

/// Remove the arguments that name a path to exclude, so a command that
/// deliberately skips a protected path is not read as touching it.
///
/// Only tar and rsync carry the --exclude forms, and only git carries the
/// pathspec :(exclude) and :! forms, so the program word decides which forms
/// are stripped. A token that merely looks like an exclusion on another
/// program is a positional argument, and a path there is a real target the
/// command would touch.
///
/// Only a single command is stripped. When the text can run more than one
/// program, a later segment can name a protected path as a real target, and
/// reading the whole text as one program would let that write escape, so such
/// a text is left whole and every segment's path still hits.
pub(super) fn strip_exclusions(content: &str) -> String {
    if has_nested_shell_syntax(content) {
        return content.to_string();
    }
    let prefixes: &[&str] = match leading_command(content).as_deref() {
        Some("tar" | "rsync") => &["--exclude=", "--exclude"],
        Some("git") => &[":(exclude)", ":!"],
        _ => return content.to_string(),
    };
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some((at, prefix)) = find_exclusion_start(rest, prefixes) {
        out.push_str(&rest[..at]);
        rest = skip_exclusion_value(&rest[at + prefix.len()..], prefix);
    }
    out.push_str(rest);
    out
}

/// Whether the text carries a shell expansion or a command separator, so a
/// single program word does not describe everything it runs. A substitution
/// (dollar-paren or backtick) or a process substitution runs a nested command
/// before the outer program, and a separator chains another command; a text
/// with any of these is left whole so every segment's path still hits.
///
/// The markers are read over the raw text, without unwinding quotes. A value
/// that spells an expansion is refused whole rather than assumed literal,
/// which over-asks in the rare quoted case but never lets a write escape. A
/// bare parenthesis is not a marker on its own: a subshell runs only at
/// command position, and the only way to reach one is at the start, where the
/// program word is then not tar, rsync, or git, or after a separator, which is
/// itself a marker.
fn has_nested_shell_syntax(content: &str) -> bool {
    const MARKERS: [&str; 6] = ["$", "`", ";", "|", "\n", "&"];
    MARKERS.iter().any(|marker| content.contains(marker))
        || content.contains("<(")
        || content.contains(">(")
}

/// The program word that begins the command, lowercased, skipping leading
/// environment assignments (name=value) and flags so a prefixed invocation
/// still names the program. None when the command names no program word.
fn leading_command(content: &str) -> Option<String> {
    content
        .split_whitespace()
        .find(|word| !word.contains('=') && !word.starts_with('-'))
        .map(|word| word.to_ascii_lowercase())
}

/// The byte offset and matched prefix of the next exclusion argument in the
/// text, if any. A prefix counts only at a word boundary: at the start, after
/// whitespace, or after a quote, so an embedded run of characters does not
/// match. The bare --exclude also needs whitespace after it, so a longer flag
/// of the same stem (--exclude-dir, --exclude-from) is not read as it.
fn find_exclusion_start<'a>(text: &'a str, prefixes: &[&'a str]) -> Option<(usize, &'a str)> {
    prefixes
        .iter()
        .flat_map(|prefix| {
            text.match_indices(*prefix)
                .filter(|(at, _)| is_word_boundary(text, *at))
                .filter(|(at, matched)| {
                    matched.ends_with('=')
                        || matched.ends_with(')')
                        || matched.ends_with('!')
                        || text[at + matched.len()..]
                            .chars()
                            .next()
                            .is_some_and(char::is_whitespace)
                })
        })
        .min_by_key(|(at, _)| *at)
}

/// Whether the byte before an offset is the start of the text or a separator
/// that begins a new argument.
fn is_word_boundary(text: &str, at: usize) -> bool {
    at == 0
        || text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_whitespace() || c == '\'' || c == '"')
}

/// The remaining text after one exclusion prefix and the value it carries.
/// The --exclude form with no equals takes the next whitespace-delimited word;
/// every other form takes the run up to the next whitespace or the quote that
/// closes it.
fn skip_exclusion_value<'a>(tail: &'a str, prefix: &str) -> &'a str {
    let after_prefix = if prefix == "--exclude" {
        tail.trim_start()
    } else {
        tail
    };
    let mut chars = after_prefix.char_indices();
    match chars.next() {
        Some((_, q @ ('\'' | '"'))) => {
            for (i, c) in chars {
                if c == q {
                    return &after_prefix[i + 1..];
                }
            }
            ""
        }
        Some(_) => {
            let end = after_prefix
                .char_indices()
                .find(|(_, c)| c.is_whitespace())
                .map(|(i, _)| i)
                .unwrap_or(after_prefix.len());
            &after_prefix[end..]
        }
        None => "",
    }
}
