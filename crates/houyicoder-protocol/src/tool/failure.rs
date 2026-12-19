//! Whether a durable tool result reports a failure.
//!
//! The trajectory header counts failures, and the transcript colors a tool
//! chip, so both must read the same rule: an error key or success false is a
//! failure, and a bash command whose non-zero exit is its own verdict is not.
//! A result the runner wrote for a call that never ran is neither, and the
//! marker it carries says so; a call someone refused carries a second marker,
//! because a refusal is a decision about the call rather than a missing
//! result. Keeping the rule here, beside the event types it reads, means the
//! consumers cannot drift apart.

use serde_json::Value;

use super::bash_command::{
    has_top_level_pipe, simple_command_word, split_top_level_stages, strip_env_prefix,
};

/// How much of a command a fold keeps for the failure rule. One entry exists
/// per call still awaiting its result, so a command carrying a long body must
/// not be carried whole.
const RETAINED_COMMAND_CAP: usize = 512;

/// The command text a later failure verdict reads, reduced to what that
/// verdict can use.
///
/// A leading cd into one literal directory and its single trailing command is
/// kept whole (within the cap), so the verdict can strip the cd and read the
/// trailing command's own exit; simple_command_word refuses the compound, so
/// this is checked first. An and-or-semicolon chain is likewise kept whole
/// (within the cap) so the folded path can read its trailing query's own exit
/// exactly as the live path does. Any other compound command yields None: its
/// exit status belongs to its last stage, so the rule refuses it. A command
/// carrying a line break or more text than RETAINED_COMMAND_CAP is reduced to
/// the least text that still yields the verdict the whole command yields: the
/// canonical git diff invocation when the command is one, and its command word
/// otherwise. Everything else is kept whole.
///
/// The reduction is only sound because the failure rule reads no more than
/// this: the command word, for git the subcommand and its exit flag, for a
/// cd-led shape the leading cd and the trailing command word, and for a
/// read-only chain its trailing query. A fold that stores this text therefore
/// judges a call exactly as a reader that passes the call input straight to
/// the rule does.
pub fn retained_command(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if trimmed.len() <= RETAINED_COMMAND_CAP
        && (command_after_cd(trimmed).is_some() || last_chain_stage(trimmed).is_some())
    {
        return Some(trimmed.to_string());
    }
    let word = simple_command_word(trimmed)?;
    if trimmed.contains('\n') || trimmed.len() > RETAINED_COMMAND_CAP {
        // Only a git invocation can be recognised by its subcommand and flag;
        // any other command word keeps its own verdict.
        if word == "git" && git_diff_reports_change(trimmed) {
            return Some("git diff --exit-code".to_string());
        }
        return Some(word.to_string());
    }
    Some(trimmed.to_string())
}

/// The call input a failure verdict reads, rebuilt from retained command text.
///
/// A call that kept no command passes null, which the rule treats as a call
/// it knows nothing about.
pub fn failure_rule_input(command: Option<&str>) -> Value {
    match command {
        Some(command) => serde_json::json!({ "command": command }),
        None => Value::Null,
    }
}

/// Whether a tool result's output reports a failure.
///
/// An error key or success false is a failure. For bash, a non-zero exit is
/// not always one: grep exits 1 when there are no matches and diff exits 1
/// when files differ, and both are the command reporting its result rather
/// than failing. The command text (from the call's input) is inspected to
/// recognize those, so they are not counted as failures. Other tools keep the
/// plain error-key rule.
///
/// A result whose call is outside the read window has no tool or input to
/// consult; callers pass an empty tool name and a null input, which applies
/// the plain rule.
pub fn tool_result_failed(output: &Value, tool_name: &str, call_input: &Value) -> bool {
    if tool_result_not_run(output) {
        return false;
    }
    let has_error = output.get("error").is_some();
    let success_false = output.get("success").and_then(|v| v.as_bool()) == Some(false);
    if !has_error && !success_false {
        return false;
    }
    if tool_name == "bash" && !has_error {
        let exit_code = output
            .get("exit_code")
            .and_then(|c| c.as_i64())
            .unwrap_or(0);
        let command = call_input
            .get("command")
            .and_then(|c| c.as_str())
            .unwrap_or("");
        if exit_code != 0 && command_succeeded(command, exit_code, stderr_is_empty(output)) {
            return false;
        }
    }
    true
}

/// Whether a finished bash command reports success: a zero exit, a semantic
/// exit (grep found nothing, diff found a difference), or the same on the
/// trailing stage of an and-or-semicolon chain when the whole call wrote no
/// stderr. One rule, so a command cannot count as success on the tool-result
/// path and failure on the background status path.
///
/// A compound command's exit belongs to its last stage. When that last stage
/// is a read-only query whose non-zero exit is itself the answer (grep, rg,
/// diff), every earlier stage joined to it by && is a known read-only stage,
/// and the whole call wrote nothing to stderr, the exit is the query's verdict
/// and not an earlier failure the operator swallowed. A pipeline is left out:
/// its exit is the last pipe stage's, but a non-query upstream can still be
/// the cause, and the shape is rarer than the plain chain. A cd into a missing
/// directory writes to stderr, so requiring empty stderr keeps that exit a
/// failure too.
fn command_succeeded(command: &str, exit_code: i64, stderr_empty: bool) -> bool {
    if exit_code == 0 || exit_is_semantic_success(command, exit_code) {
        return true;
    }
    if !stderr_empty {
        return false;
    }
    // Empty stderr means the leading literal cd succeeded, so the rest of the
    // chain owns the exit and is judged by its trailing query exactly as a
    // chain with no cd is. A cd into a missing directory would have written to
    // stderr, so this branch never hides that failure.
    if let Some(tail) = command_after_cd(command) {
        return exit_is_semantic_success(tail, exit_code)
            || trailing_query_succeeded(tail, exit_code);
    }
    trailing_query_succeeded(command, exit_code)
}

/// Whether the result carries no stderr text, the condition under which a
/// leading cd is known to have succeeded and its trailing command to own the
/// exit status. Only an explicit empty string counts: an absent field or a
/// block marker (stderr externalized to a stored block) is not evidence that
/// nothing was written, so it reads as non-empty and the exemption does not
/// apply.
fn stderr_is_empty(output: &Value) -> bool {
    matches!(output.get("stderr"), Some(Value::String(text)) if text.is_empty())
}

/// The simple command after a leading cd into one literal directory and the and
/// operator, when the call is exactly that shape. None when the head is not a
/// plain cd into one token, the directory carries an expansion or redirect, the
/// tail carries a background ampersand or a newline, or the tail is empty. An
/// and-or-semicolon chain after the cd is allowed: the trailing query check
/// judges its last stage when the earlier &&-linked stages are read-only and
/// wrote no stderr.
fn command_after_cd(command: &str) -> Option<&str> {
    let (head, tail) = split_top_level_and(command.trim())?;
    if !is_one_literal_cd(head) {
        return None;
    }
    let tail = tail.trim();
    if tail.is_empty() || tail.contains('\n') || has_background_ampersand(tail) {
        return None;
    }
    Some(tail)
}

/// Whether an unquoted single ampersand runs a command in the background. The
/// and operator pairs and redirection ampersands are not background markers.
pub(super) fn has_background_ampersand(command: &str) -> bool {
    let bytes = command.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    for (index, byte) in bytes.iter().enumerate() {
        match *byte {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'&' if !in_single && !in_double => {
                let prev = index.checked_sub(1).and_then(|i| bytes.get(i)).copied();
                let next = bytes.get(index + 1).copied();
                let is_and_pair = prev == Some(b'&') || next == Some(b'&');
                let is_redirect = prev == Some(b'>') || prev == Some(b'<') || next == Some(b'>');
                if !is_and_pair && !is_redirect {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The command with a trailing harmless null redirect removed, so a query
/// command word survives a redirect sent to /dev/null. The digit form only
/// matches a standalone descriptor: a descriptor digit glued to a word is
/// part of that word, not a redirect.
fn strip_trailing_null_redirect(command: &str) -> &str {
    let trimmed = command.trim();
    for suffix in ["2>/dev/null", ">/dev/null"] {
        if let Some(head) = trimmed.strip_suffix(suffix) {
            let glued_digit = suffix.starts_with('2')
                && trimmed[..head.len()]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
            let head = head.trim_end();
            if !glued_digit && !head.is_empty() && !head.ends_with(['|', '&', ';', '<', '>']) {
                return head;
            }
        }
    }
    trimmed
}

/// Whether a chained command's last stage is a read-only query whose non-zero
/// exit is the answer. The whole command must be an and-or-semicolon chain
/// with no pipeline (a pipeline's exit is its last stage's, but a non-query
/// upstream can cause it, so this check does not judge a pipe), and the final
/// stage after the last top-level separator must be a simple grep, rg, or
/// diff whose semantic exit matches. Combined with the empty-stderr guard in
/// command_succeeded, a chain like a status print followed by a search that
/// found nothing counts as the search's own verdict, not a failure.
fn trailing_query_succeeded(command: &str, exit_code: i64) -> bool {
    if has_top_level_pipe(command) || contains_dynamic_cd_stage(command) {
        return false;
    }
    let Some(stages) = split_chain_stages(command) else {
        return false;
    };
    let tail = stages.last().map(|(_, stage)| stage.trim()).unwrap_or("");
    if stages.len() < 2 || tail.is_empty() || has_background_ampersand(tail) {
        return false;
    }
    if !chain_stages_are_read_only(&stages) {
        return false;
    }
    exit_is_semantic_success(tail, exit_code)
}

/// A top-level separator before a chain stage.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChainOp {
    And,
    Semicolon,
}

/// Split a command into its stages together with the separator before each
/// stage. The first stage carries None. None when the command carries a line
/// break or an unbalanced quote, neither of which can be split with
/// confidence; a separator inside quotes stays within its stage.
fn split_chain_stages(command: &str) -> Option<Vec<(Option<ChainOp>, &str)>> {
    let bytes = command.as_bytes();
    let mut stages = Vec::new();
    let mut start = 0;
    let mut op = None;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'\n' if !in_single && !in_double => return None,
            b'&' if !in_single && !in_double && bytes.get(i + 1) == Some(&b'&') => {
                stages.push((op, &command[start..i]));
                op = Some(ChainOp::And);
                i += 2;
                start = i;
                continue;
            }
            b';' if !in_single && !in_double => {
                stages.push((op, &command[start..i]));
                op = Some(ChainOp::Semicolon);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if in_single || in_double {
        return None;
    }
    stages.push((op, &command[start..]));
    Some(stages)
}

/// Whether a stage is a locating or read-only display command from the
/// allowlist that precedes a trailing && query. A stage carrying a background
/// ampersand is refused, and a stage carrying a redirect other than echo or
/// printf is refused so an allowlisted command cannot hide a silent failure
/// behind a redirect. sed is allowed for display ranges only: a script using
/// its quit command can choose the exit status, so that shape is refused.
fn is_read_only_stage(stage: &str) -> bool {
    let stage = stage.trim();
    if has_background_ampersand(stage) {
        return false;
    }
    if is_one_literal_cd(stage) {
        return true;
    }
    let Some(word) = simple_command_word(stage) else {
        return false;
    };
    if has_shell_redirect(stage)
        && !(matches!(word, "echo" | "printf") && redirects_only_to_null_or_dup(stage))
    {
        return false;
    }
    if matches!(
        word,
        "true" | "pwd" | "echo" | "printf" | "cat" | "head" | "tail" | "wc" | "nl" | "ls" | "stat"
    ) {
        return true;
    }
    if word == "sed" {
        return sed_display_only(strip_env_prefix(stage));
    }
    word == "git" && git_status_or_log(strip_env_prefix(stage))
}

/// Whether a command carries an unquoted redirection operator.
fn has_shell_redirect(command: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    for byte in command.bytes() {
        match byte {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'<' | b'>' if !in_single && !in_double => return true,
            _ => {}
        }
    }
    false
}

/// Whether every unquoted redirection target is /dev/null or a descriptor
/// duplicate. A redirect to any other target can fail without writing to the
/// command stderr once stderr is redirected, so such a stage is not treated
/// as read-only.
fn redirects_only_to_null_or_dup(command: &str) -> bool {
    let bytes = command.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => {
                in_single = !in_single;
                i += 1;
            }
            b'"' if !in_single => {
                in_double = !in_double;
                i += 1;
            }
            b'<' | b'>' if !in_single && !in_double => {
                let mut j = i + 1;
                if bytes.get(j).is_some_and(|b| *b == b'>' || *b == b'<') {
                    j += 1;
                }
                while bytes.get(j).is_some_and(|b| b.is_ascii_whitespace()) {
                    j += 1;
                }
                let start = j;
                while bytes.get(j).is_some_and(|b| {
                    !b.is_ascii_whitespace() && !matches!(b, b';' | b'|' | b'<' | b'>')
                }) {
                    j += 1;
                }
                let target = &command[start..j];
                if !matches!(target, "/dev/null" | "&1" | "&2") {
                    return false;
                }
                i = j;
            }
            _ => i += 1,
        }
    }
    true
}

/// Whether a sed invocation carries a display script with no quit command.
/// The stage is the env-stripped command. A script read from a file is
/// refused, since its commands cannot be read here, a script containing q or
/// Q is refused because that command sets the process exit status without
/// writing to stderr, and in-place options are refused because they mutate.
pub(super) fn sed_display_only(stage: &str) -> bool {
    let mut words = stage.split_whitespace().skip(1);
    let mut script_seen = false;
    while let Some(word) = words.next() {
        if let Some(long) = word.strip_prefix("--") {
            if let Some(script) = long.strip_prefix("expression=") {
                if script.contains(['q', 'Q']) {
                    return false;
                }
                script_seen = true;
            } else if long == "expression" {
                let Some(script) = words.next() else {
                    return false;
                };
                if script.contains(['q', 'Q']) {
                    return false;
                }
                script_seen = true;
            } else if !matches!(
                long,
                "quiet" | "silent" | "posix" | "separate" | "unbuffered" | "null-data"
            ) {
                return false;
            }
            continue;
        }
        if let Some(short) = word.strip_prefix('-').filter(|s| !s.is_empty()) {
            let mut flags = short.chars();
            while let Some(flag) = flags.next() {
                match flag {
                    'e' => {
                        let rest: String = flags.collect();
                        let script = if rest.is_empty() {
                            let Some(script) = words.next() else {
                                return false;
                            };
                            script.to_string()
                        } else {
                            rest
                        };
                        if script.contains(['q', 'Q']) {
                            return false;
                        }
                        script_seen = true;
                        break;
                    }
                    'f' | 'i' => return false,
                    'n' | 'E' | 'r' | 'u' | 's' | 'z' => {}
                    _ => return false,
                }
            }
            continue;
        }
        if !script_seen {
            if word.contains(['q', 'Q']) {
                return false;
            }
            script_seen = true;
        }
    }
    script_seen
}

/// Whether a git invocation selects the status or log subcommand, after the
/// global options that take a value.
fn git_status_or_log(stage: &str) -> bool {
    let mut words = stage.split_whitespace().skip(1);
    while let Some(word) = words.next() {
        match word {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" => {
                words.next();
            }
            w if w.starts_with('-') => {}
            w => return matches!(w, "status" | "log"),
        }
    }
    false
}

/// Whether every stage joined by && ahead of the final query is a known
/// read-only stage. A semicolon starts an independent segment, so only the
/// contiguous run that ends at the final query is checked.
fn chain_stages_are_read_only(stages: &[(Option<ChainOp>, &str)]) -> bool {
    let mut index = stages.len().saturating_sub(1);
    while index > 0 && stages[index].0 == Some(ChainOp::And) {
        if !is_read_only_stage(stages[index - 1].1) {
            return false;
        }
        index -= 1;
    }
    true
}

/// Whether any chain stage is a cd that is not one literal directory. A
/// literal cd either succeeds or writes to stderr, so with empty stderr it
/// cannot short-circuit silently; a dynamic cd can change directory without a
/// word on stderr (an empty expansion sends cd to the home directory and
/// succeeds), so its trailing query's no-match exit is not proof the search
/// ran where the caller meant.
fn contains_dynamic_cd_stage(command: &str) -> bool {
    let Some(stages) = split_top_level_stages(command) else {
        return true;
    };
    stages
        .iter()
        .any(|stage| stage.split_whitespace().next() == Some("cd") && !is_one_literal_cd(stage))
}

/// The text after the last top-level and-or-semicolon separator, or None when
/// the command carries no such separator, a line break, or an unbalanced
/// quote. A separator inside quotes does not count, so a path or pattern
/// carrying its own punctuation stays one stage.
fn last_chain_stage(command: &str) -> Option<&str> {
    let stages = split_top_level_stages(command)?;
    if stages.len() < 2 {
        return None;
    }
    let tail = stages.last()?.trim();
    if tail.is_empty() || has_background_ampersand(tail) {
        return None;
    }
    Some(tail)
}

/// Split a command at its first and operator outside quoted text, so a path
/// that carries two ampersands inside quotes is not mistaken for the operator.
fn split_top_level_and(command: &str) -> Option<(&str, &str)> {
    let bytes = command.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'&' if !in_single && !in_double && bytes[i + 1] == b'&' => {
                return Some((&command[..i], &command[i + 2..]));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Whether the head is exactly a cd into one literal directory: either a plain
/// word, or a single- or double-quoted word whose inside carries no expansion.
pub(super) fn is_one_literal_cd(head: &str) -> bool {
    let head = head.trim();
    let Some(rest) = head.strip_prefix("cd") else {
        return false;
    };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    let rest = rest.trim_start();
    let dir_end = match rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
        Some(quote) => match rest[1..].find(quote) {
            Some(offset) => offset + 2,
            None => return false,
        },
        None => rest.find(char::is_whitespace).unwrap_or(rest.len()),
    };
    if !rest[dir_end..].trim().is_empty() {
        return false;
    }
    is_literal_dir(&rest[..dir_end])
}

/// Whether a directory token is literal: a plain word with no expansion or
/// redirect, or a clean quoted word whose inside carries no expansion.
fn is_literal_dir(dir: &str) -> bool {
    if dir.len() >= 2 {
        if let Some(inner) = dir.strip_prefix('\'').and_then(|d| d.strip_suffix('\'')) {
            return !inner.is_empty() && !inner.contains('\'');
        }
        if let Some(inner) = dir.strip_prefix('"').and_then(|d| d.strip_suffix('"')) {
            return !inner.is_empty() && !inner.contains(['"', '$', '`', '\\']);
        }
    }
    !dir.is_empty() && !dir.contains(['$', '`', '>', '<', '(', ')', '"', '\'', ';', '|', '&'])
}

/// Whether a bash command's exit status reports success, including the exits
/// that are the command's own verdict rather than a failure.
///
/// A background task reads its ending through this, and a tool result reads
/// the same rule, so one finished command cannot count as a success on one
/// path and a failure on the other. The caller passes the command's stderr so
/// the leading-cd exemption applies here exactly as it does to a tool result.
pub fn bash_exit_succeeded(command: &str, exit_code: i64, stderr: &str) -> bool {
    command_succeeded(command, exit_code, stderr.is_empty())
}

/// Whether a durable tool result says its call never ran.
///
/// The runner answers a call it did not execute — the turn ended while the
/// call was pending, the user rejected it, the tool is gone — with a result
/// that names the reason. That text is a fact about the call, not a verdict
/// on an execution: nothing ran, so the result is neither a success nor a
/// failure and a count of either must leave it out.
pub fn tool_result_not_run(output: &Value) -> bool {
    output.get("not_run").and_then(Value::as_bool) == Some(true)
}

/// Whether a durable tool result says the call was refused before it ran.
///
/// A refusal is a decision against the call: the user declined the approval
/// card, or a hook denied, asked about, or gave feedback on it. The runner
/// records it under a refused object naming who refused the call and which
/// verdict the refusal came from. A refusal is also a call that never ran,
/// so a reader that separates the two reads this first.
///
/// The test is the presence of the marker, not a recognized verdict inside
/// it: a refusal recorded by a later engine still counts as one here, and a
/// reader that also wants the verdict reads the object itself.
pub fn tool_result_refused(output: &Value) -> bool {
    output
        .get("refused")
        .is_some_and(|refused| refused.is_object())
}

/// Whether a durable tool result says a hook blocked the call before it ran.
///
/// Both a user rejection on an approval card and a hook block record a refusal
/// object so the session tallies keep them out of execution failures. On
/// screen the two carry different meaning: a user rejection is the operator's
/// own choice, whereas a hook block is a policy violation whose full diagnostic
/// body needs error-grade emphasis.
pub fn is_hook_refusal(output: &Value) -> bool {
    output
        .get("refused")
        .and_then(|refused| refused.get("by"))
        .and_then(Value::as_str)
        == Some("hook")
}

/// Whether a bash command's non-zero exit is a semantic success (the command
/// did its job), not a failure. grep exits 1 when no matches are found; diff
/// exits 1 when files differ; both are the command reporting a result, not
/// failing. A compound command yields no command word (its exit code belongs
/// to the last stage), so it stays a failure on non-zero.
fn exit_is_semantic_success(command: &str, exit_code: i64) -> bool {
    let command = strip_trailing_null_redirect(command);
    let Some(word) = simple_command_word(command) else {
        return false;
    };
    match (word, exit_code) {
        ("grep", 1) => true, // no matches — the command succeeded
        ("rg", 1) => true,   // ripgrep — same
        ("diff", 1) => true, // files differ — the command succeeded
        // git diff only reports a difference through its exit status when
        // asked to, and every other git failure also exits 1, so both the
        // subcommand and the flag have to be there for the status to be an
        // answer rather than an error.
        ("git", 1) => git_diff_reports_change(command),
        _ => false,
    }
}

/// Whether a git invocation is a diff that was asked to report a change
/// through its exit status. Global options sit between git and the
/// subcommand, and the ones that take a value would otherwise be read as the
/// subcommand name.
fn git_diff_reports_change(command: &str) -> bool {
    let mut words = command.split_whitespace().skip(1).peekable();
    let mut subcommand = None;
    while let Some(word) = words.next() {
        match word {
            // Global options that consume the following word.
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path" => {
                words.next();
            }
            w if w.starts_with('-') => {}
            w => {
                subcommand = Some(w);
                break;
            }
        }
    }
    subcommand == Some("diff") && words.any(|w| w == "--exit-code" || w == "--quiet")
}

#[cfg(test)]
mod tests;

/// The tool a model delegation is issued through. Its launch result is not
/// the delegation's outcome; the return's status is.
pub const DELEGATION_TOOL: &str = "agent";

/// Whether a call's result counts as a failure in the session's tallies.
///
/// A delegation's launch result is not its outcome; its return's status is,
/// and that is counted when the return arrives. Every other tool reads the
/// shared failure rule.
pub fn call_result_failed(output: &Value, tool_name: &str, call_input: &Value) -> bool {
    tool_name != DELEGATION_TOOL && tool_result_failed(output, tool_name, call_input)
}

/// Whether a delegated run ended without its result.
///
/// A delegation is one call from the parent's side, so a run that failed,
/// timed out, hit its turn limit, or was stopped counts as one failure of
/// that call. A run still in flight has no status yet and is not a failure.
/// Every count of failures reads this one rule, so the turn rows, the session
/// header, and the turn detail agree.
pub fn delegation_failed(status: &str) -> bool {
    !matches!(status, "" | "completed" | "ok")
}
