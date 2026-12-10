//! Read-only inspection rules for protected configuration markers and
//! metadata-only probes on credential paths.

use houyicoder_api::sandbox::{fence_covers_all_hits, names_credential_path};
use houyicoder_api::shell::heredoc::strip_quoted_heredoc_bodies;

use super::effect::is_temp_output_target;
use super::protected_write::writes_fence_denied_path;
use super::readonly::{
    command_reads_only, expand_readonly_clauses, strip_readonly_constructs, substitutions_read_only,
};
use super::{
    decode_shell_word, is_attestable, is_env_assignment, quotes_balanced, shell_word_spans,
    split_compound, strip_safe_redirects,
};
use crate::safety::{marker_hit, verified_inline_body};
use houyicoder_api::shell::interpreter::is_interpreter_name;

/// Allowed unary file-attribute flags on test or bracket commands that inspect
/// inode metadata without reading file bytes.
const METADATA_TEST_FLAGS: &[&str] = &[
    "-e", "-f", "-d", "-r", "-w", "-x", "-s", "-L", "-h", "-O", "-G", "-p", "-S", "-b", "-c",
];

/// Search programs whose first operand is a pattern, not a path. A pattern that
/// happens to contain a marker like .ssh or .git names no file, so the scan
/// must not treat it as a protected target.
const SEARCH_PROGRAMS: &[&str] = &["grep", "egrep", "fgrep", "rg"];

/// Options of a search program that take the pattern as their value, so the
/// word after them is a pattern even though later operands are paths.
// Only -e/--regexp carry a literal pattern. grep -f and rg -f/--file name a
// pattern file that is read from disk, so their value stays a discovered read
// target and must not be masked.
const SEARCH_PATTERN_VALUE_FLAGS: &[&str] = &["-e", "--regexp"];

/// A copy of the segment with its search pattern replaced by a neutral token,
/// so a marker spelled inside the pattern is not read as a path target. Only a
/// segment that runs a search program with a literal pattern is rewritten; the
/// pattern that follows -e/--regexp is masked too. A pattern supplied through a
/// shell expansion, or a program that is not a search, is returned unchanged,
/// so a real path target stays visible to every caller. A pattern read from a
/// pattern file (grep -f) is a disk read and is never masked.
pub(crate) fn mask_search_pattern(segment: &str) -> String {
    let spans = shell_word_spans(segment);
    let Some(program) = spans.first().map(|s| s.rsplit('/').next().unwrap_or(s)) else {
        return segment.to_string();
    };
    if !SEARCH_PROGRAMS.contains(&program) {
        return segment.to_string();
    }
    // When the pattern comes from a file (-f/--file, possibly inside a short
    // cluster like -rf or -rnf), that value and every other operand are disk
    // paths, not an inert pattern, so nothing is masked and a credential file
    // stays visible to the path scan.
    if spans
        .iter()
        .any(|word| *word == "--file" || word.starts_with("--file=") || short_cluster_has_f(word))
    {
        return segment.to_string();
    }
    // Walk the words after the program to find the pattern operand. A flag
    // that takes the pattern as its value marks the next word; an option that
    // is not a pattern value is skipped; the first bare word is the pattern.
    let mut masked: Option<usize> = None;
    let mut index = 1;
    while index < spans.len() {
        let word = spans[index];
        if word == "--" {
            index += 1;
            continue;
        }
        if SEARCH_PATTERN_VALUE_FLAGS.contains(&word) {
            masked = Some(index + 1);
            break;
        }
        if word.starts_with('-') {
            index += 1;
            continue;
        }
        masked = Some(index);
        break;
    }
    let Some(masked) = masked else {
        return segment.to_string();
    };
    let Some(pattern) = spans.get(masked).copied() else {
        return segment.to_string();
    };
    // A pattern with an expansion is not a literal the scan can follow, but it
    // is still a pattern, not a path, so masking it is safe either way.
    replace_span(segment, pattern)
}

/// Whether a single-dash short option cluster such as -rf or -rnf carries the
/// f flag, which for a search program names a pattern file. A long option
/// (double dash) is handled separately, so only a single-dash cluster is read.
fn short_cluster_has_f(word: &str) -> bool {
    let Some(rest) = word.strip_prefix('-') else {
        return false;
    };
    !rest.starts_with('-') && rest.chars().any(|c| c == 'f')
}

/// Replace the first occurrence of a word span with a neutral placeholder,
/// keeping the surrounding text. The span came from this segment, so the find
/// is exact.
fn replace_span(segment: &str, word: &str) -> String {
    match segment.find(word) {
        Some(at) => {
            let mut out = String::with_capacity(segment.len());
            out.push_str(&segment[..at]);
            out.push_str("__pattern__");
            out.push_str(&segment[at + word.len()..]);
            out
        }
        None => segment.to_string(),
    }
}

/// Whether a shell command that references a protected marker only inspects it
/// with read-only commands and writes nothing to a protected path.
#[cfg(test)]
pub fn reads_only_protected(command: &str) -> bool {
    let stripped = strip_quoted_heredoc_bodies(command);
    if !quotes_balanced(&stripped) {
        return false;
    }
    let raw_segments = split_compound(&stripped);
    let refs: Vec<&str> = raw_segments.iter().map(String::as_str).collect();
    let Some(segments) = expand_readonly_clauses(&refs) else {
        return false;
    };
    let mut saw_protected = false;
    for segment in &segments {
        if !marker_hit(segment) {
            continue;
        }
        saw_protected = true;
        if !is_readonly_protected_segment(segment) {
            return false;
        }
    }
    saw_protected
}

/// Whether a shell command reads bytes from a credential file or directory,
/// excluding literal echo banners and metadata-only permission bit checks.
pub(crate) fn reads_credential_content(command: &str) -> bool {
    let stripped = strip_quoted_heredoc_bodies(command);
    if !names_credential_path(&stripped) {
        return false;
    }
    if !quotes_balanced(&stripped) {
        return true;
    }
    let raw_segments = split_compound(&stripped);
    let refs: Vec<&str> = raw_segments.iter().map(String::as_str).collect();
    let Some(segments) = expand_readonly_clauses(&refs) else {
        return true;
    };
    segments.iter().any(|seg| {
        let scan = mask_search_pattern(seg);
        names_credential_path(&scan) && !is_metadata_only_credential_segment(seg)
    })
}

fn is_readonly_protected_segment(segment: &str) -> bool {
    // A unary metadata test on a path that carries an expansion still only
    // stats the inode, never reading file bytes, so a protected marker spelled
    // in the operand is inspected, not read. This is the loop-body shape where
    // a loop variable stands in for the path.
    if unary_metadata_test_with_expansion(segment) {
        return true;
    }
    let cleaned = strip_safe_redirects(segment);
    let Some((rewritten, bodies)) = strip_readonly_constructs(&cleaned) else {
        return false;
    };
    if bodies.iter().any(|body| reads_credential_content(body)) || !substitutions_read_only(&bodies)
    {
        return false;
    }
    let mut words: Vec<String> = Vec::new();
    for raw in shell_word_spans(&rewritten) {
        if is_env_assignment(raw) {
            continue;
        }
        let Some(decoded) = decode_shell_word(raw) else {
            // A copy into a session-temporary child names its destination with
            // $TMPDIR, which the decoder refuses because of the expansion. The
            // copy still only reads its source, so the protected path it names
            // is on the read side; the scratch-destination check reads the raw
            // spelling, so it can still clear the segment. Any other command
            // with an undecodable word is not a provable read.
            let first = rewritten.split_whitespace().next().unwrap_or("");
            let is_copy = matches!(first, "cp" | "install" | "ln");
            return is_copy && bodies.is_empty() && copy_targets_scratch(&rewritten);
        };
        words.push(decoded);
    }
    let Some(cmd) = words.first().map(String::as_str) else {
        return false;
    };
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    if cmd == "cd" {
        return bodies.is_empty()
            && args.len() <= 1
            && args.iter().all(|a| !a.contains(['$', '`', '>', '<']));
    }
    // A copy whose destination is a session-temporary child only reads its
    // source, so a protected path it names sits on the read side and the copy
    // does not write it. The destination must be provably scratch, so a copy
    // of a protected file into a location the copy could leave behind is not
    // waived.
    if matches!(cmd, "cp" | "install" | "ln") && bodies.is_empty() && copy_targets_scratch(segment)
    {
        return true;
    }
    // An interpreter whose inline or quoted-heredoc body is a proven read-only
    // program reads the protected path it names. The body proof rejects a
    // credential, a control or startup path, and any write-mode open, so a
    // memory note the body only reads is a read regardless of the multi-line
    // spelling a one-liner carries.
    if is_interpreter_name(cmd) && verified_inline_body(segment) {
        return true;
    }
    command_reads_only(cmd, &args, &rewritten, false)
}

/// Whether a copy command's destination operand names a session-temporary
/// scratch path, reading the raw spelling so a $TMPDIR destination the word
/// decoder refuses is still recognized. The destination is the last
/// non-option, non-assignment word. A target-directory option puts the
/// destination in the option's value rather than the last operand, so a copy
/// carrying one is not proven scratch here and stays guarded.
fn copy_targets_scratch(segment: &str) -> bool {
    let tokens: Vec<&str> = segment.split_whitespace().collect();
    // A target-directory option moves the destination out of the last operand
    // and into the option's value, so the last operand is then a source. Match
    // every spelling: the short flag alone, with an attached value (-t DIR,
    // -tDIR), or inside a short cluster (-rt DIR); and the long flag, including
    // a GNU unambiguous abbreviation (--target-dir, --target). Any such token
    // makes the copy unprovable here and it stays guarded.
    if tokens.iter().any(|t| {
        (t.starts_with('-') && !t.starts_with("--") && t.len() > 1 && t[1..].contains('t'))
            || t.starts_with("--target")
    }) {
        return false;
    }
    let mut destination: Option<&str> = None;
    for token in tokens.iter().skip(1) {
        if token.is_empty() || token.starts_with('-') || is_env_assignment(token) {
            continue;
        }
        destination = Some(token);
    }
    destination.is_some_and(|d| is_temp_output_target(d.trim_matches(['\'', '"'])))
}

/// Whether every expanded segment touching a protected or credential path
/// is independently cleared, either by static read-only proof (or literal
/// output / metadata-only check) or by the kernel write fence covering every
/// protected marker in that segment without writing it.
pub(crate) fn protected_segments_waived(command: &str, fence_denies_control: bool) -> bool {
    let stripped = strip_quoted_heredoc_bodies(command);
    if !quotes_balanced(&stripped) {
        return false;
    }
    let raw_segments = split_compound(&stripped);
    let refs: Vec<&str> = raw_segments.iter().map(String::as_str).collect();
    let Some(segments) = expand_readonly_clauses(&refs) else {
        return false;
    };
    segments.iter().all(|segment| {
        let scan = mask_search_pattern(segment);
        if names_credential_path(&scan) && !is_metadata_only_credential_segment(segment) {
            return false;
        }
        if !marker_hit(&scan) {
            return true;
        }
        is_readonly_protected_segment(segment)
            || (fence_denies_control
                && fence_covers_all_hits(segment)
                && !writes_fence_denied_path(segment))
    })
}

/// Whether a segment mentioning a credential path only prints literal text or
/// inspects directory entries and inode metadata without reading file contents.
pub(crate) fn is_literal_output_segment(segment: &str) -> bool {
    let cleaned = strip_safe_redirects(segment);
    if !is_attestable(&cleaned) {
        return false;
    }
    let mut words: Vec<String> = Vec::new();
    for raw in shell_word_spans(&cleaned) {
        if is_env_assignment(raw) {
            return false;
        }
        let Some(decoded) = decode_shell_word(raw) else {
            return false;
        };
        words.push(decoded);
    }
    let Some(cmd) = words.first().map(String::as_str) else {
        return false;
    };
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    match cmd {
        "echo" => true,
        "printf" => !args.iter().any(|a| *a == "-v" || a.starts_with("-v")),
        _ => false,
    }
}

/// Whether a segment mentioning a credential path only prints literal text or
/// inspects directory entries and inode metadata without reading file bytes.
fn is_metadata_only_credential_segment(segment: &str) -> bool {
    if is_literal_output_segment(segment) {
        return true;
    }
    let cleaned = strip_safe_redirects(segment);
    if !is_attestable(&cleaned) {
        return false;
    }
    let mut words: Vec<String> = Vec::new();
    for raw in shell_word_spans(&cleaned) {
        if is_env_assignment(raw) {
            return false;
        }
        let Some(decoded) = decode_shell_word(raw) else {
            return false;
        };
        words.push(decoded);
    }
    let Some(cmd) = words.first().map(String::as_str) else {
        return false;
    };
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    match cmd {
        "ls" | "stat" => true,
        "test" => args_are_unary_metadata_checks(&args),
        "[" => {
            let Some((&"]", inner)) = args.split_last() else {
                return false;
            };
            args_are_unary_metadata_checks(inner)
        }
        _ => false,
    }
}

fn args_are_unary_metadata_checks(mut args: &[&str]) -> bool {
    while args.first() == Some(&"!") {
        args = &args[1..];
    }
    matches!(args, [flag, path] if METADATA_TEST_FLAGS.contains(flag) && !path.is_empty() && !path.starts_with('-'))
}

/// Whether a segment is a single unary metadata test whose path operand carries
/// a shell expansion. Such a test asks the kernel about inode attributes and
/// never opens the file for reading, so the expansion cannot turn it into a
/// content read. The flag must be one of the stat-only flags and the path must
/// be the only remaining operand, so a test that also names an output or a
/// second command is not waived.
fn unary_metadata_test_with_expansion(segment: &str) -> bool {
    let cleaned = strip_safe_redirects(segment);
    if !is_attestable(&cleaned) {
        return false;
    }
    let spans = shell_word_spans(&cleaned);
    let words: Vec<&str> = spans
        .iter()
        .copied()
        .filter(|word| !is_env_assignment(word))
        .collect();
    let (cmd, rest) = match words.split_first() {
        Some((cmd, rest)) => (*cmd, rest),
        None => return false,
    };
    let inner: &[&str] = match cmd {
        "test" => rest,
        "[" => match rest.split_last() {
            Some((&"]", inner)) => inner,
            _ => return false,
        },
        _ => return false,
    };
    let mut inner = inner;
    while inner.first() == Some(&"!") {
        inner = &inner[1..];
    }
    let [flag, path] = inner else {
        return false;
    };
    METADATA_TEST_FLAGS.contains(flag) && path.contains(['$', '`']) && !path.starts_with('-')
}
