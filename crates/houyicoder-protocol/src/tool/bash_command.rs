//! Shell command-line inspection shared by the decisions that key off which
//! command ran: the semantic-exit judgment (a non-zero exit that is not a
//! failure) and the silent-success judgment (an empty output that means done).
//! Both need the same thing — the command word of a simple command — and both
//! must refuse the same thing: a compound command, whose exit code and output
//! belong to the last stage rather than the first word. One implementation so
//! the two judgments cannot disagree about what command a line ran.

/// The command word of a simple command, or None when the line is compound.
///
/// A pipeline or a chain (pipe, semicolon, and-and, or-or) yields None: the
/// exit code and the output of such a line come from its last stage, so
/// attributing either to the first word would misread the result. "grep x |
/// head" exiting 1 means head failed, not that grep found no match.
///
/// Leading environment assignments are stripped, so FOO=bar mv a b reports
/// mv. POSIX allows any number of them before the command word.
pub fn simple_command_word(command: &str) -> Option<&str> {
    let trimmed = command.trim();
    if trimmed.contains('|')
        || trimmed.contains(';')
        || trimmed.contains("&&")
        || trimmed.contains("||")
    {
        return None;
    }
    let word = strip_env_prefix(trimmed).split_whitespace().next()?;
    if word.is_empty() { None } else { Some(word) }
}

/// Strip leading VAR=value assignments so the command word is reachable.
/// Stops at the first token that is not a well-formed assignment, so a bare
/// word or a value containing an equals sign does not consume the command.
pub(crate) fn strip_env_prefix(cmd: &str) -> &str {
    let mut rest = cmd;
    loop {
        let trimmed = rest.trim_start();
        let Some(eq) = trimmed.find('=') else {
            return trimmed;
        };
        let before = &trimmed[..eq];
        if before.is_empty()
            || !before
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return trimmed;
        }
        let after = &trimmed[eq + 1..];
        // The value runs to the next whitespace.
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        rest = &after[end..];
    }
}

/// Split a command into its and-and and semicolon stages, quote-aware, so a
/// separator inside quotes stays within one stage. None on a line break or an
/// unbalanced quote, neither of which can be split with confidence. The stages
/// are returned untrimmed; a caller trims what it needs. A pipe is not a
/// separator here, because a pipeline's pieces share one verdict rather than
/// each owning the status, and the caller judges that case apart.
pub(crate) fn split_top_level_stages(command: &str) -> Option<Vec<&str>> {
    let bytes = command.as_bytes();
    let mut stages = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'\n' if !in_single && !in_double => return None,
            b'&' if !in_single && !in_double && bytes.get(i + 1) == Some(&b'&') => {
                stages.push(&command[start..i]);
                i += 2;
                start = i;
                continue;
            }
            b';' if !in_single && !in_double => {
                stages.push(&command[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if in_single || in_double {
        return None;
    }
    stages.push(&command[start..]);
    Some(stages)
}

/// Whether a pipe operator appears outside quotes. A pipeline is excluded from
/// the trailing-query check because its exit code, though the last stage's,
/// can be caused by any upstream stage.
pub(crate) fn has_top_level_pipe(command: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    for b in command.bytes() {
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'|' if !in_single && !in_double => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests;
