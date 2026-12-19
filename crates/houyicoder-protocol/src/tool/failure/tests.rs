//! Tests for this module.

use super::*;

fn bash(command: &str) -> Value {
    serde_json::json!({ "command": command })
}

#[test]
fn test_error_key_fails() {
    assert!(tool_result_failed(
        &serde_json::json!({"error": "boom"}),
        "bash",
        &Value::Null
    ));
}

#[test]
fn test_success_false_fails() {
    assert!(tool_result_failed(
        &serde_json::json!({"success": false}),
        "read",
        &Value::Null
    ));
}

#[test]
fn test_plain_success_passes() {
    assert!(!tool_result_failed(
        &serde_json::json!({"stdout": "hi", "exit_code": 0}),
        "bash",
        &bash("echo hi")
    ));
}

/// A non-zero exit reaches the exemption only when the payload already
/// reports a failure; a bare exit code is not a failure on its own.
#[test]
fn test_bare_exit_code_passes() {
    assert!(!tool_result_failed(
        &serde_json::json!({"stdout": "", "exit_code": 1}),
        "bash",
        &bash("mv a b")
    ));
}

#[test]
fn test_semantic_exit_passes() {
    let out = serde_json::json!({"success": false, "exit_code": 1});
    assert!(!tool_result_failed(&out, "bash", &bash("grep x")));
    assert!(!tool_result_failed(&out, "bash", &bash("rg x")));
    assert!(!tool_result_failed(&out, "bash", &bash("diff a b")));
}

/// git diff reports a difference through its exit status only when the caller
/// asked for that, and every other git failure also exits 1. The flag is what
/// separates the answer from the error.
#[test]
fn test_git_diff_exit_code() {
    let out = serde_json::json!({"success": false, "exit_code": 1});
    assert!(!tool_result_failed(
        &out,
        "bash",
        &bash("git diff --exit-code HEAD~1")
    ));
    assert!(!tool_result_failed(&out, "bash", &bash("git diff --quiet")));
    assert!(
        tool_result_failed(&out, "bash", &bash("git diff HEAD~1")),
        "a plain git diff that exits 1 is an error, not a difference"
    );
    assert!(
        tool_result_failed(&out, "bash", &bash("git checkout --exit-code")),
        "the flag alone must not exempt an unrelated git subcommand"
    );
    // Global options sit between git and the subcommand, and the ones that
    // take a value must not be read as the subcommand name.
    assert!(!tool_result_failed(
        &out,
        "bash",
        &bash("git -C /work/repo diff --exit-code")
    ));
    assert!(!tool_result_failed(
        &out,
        "bash",
        &bash("git --no-pager diff --quiet")
    ));
    assert!(
        tool_result_failed(&out, "bash", &bash("git -C /work/repo status")),
        "a global option does not make an unrelated subcommand a diff"
    );
}

#[test]
fn test_plain_nonzero_fails() {
    let out = serde_json::json!({"success": false, "exit_code": 1});
    assert!(tool_result_failed(&out, "bash", &bash("mv a b")));
    assert!(tool_result_failed(&out, "bash", &bash("make")));
}

/// A compound command's exit code belongs to its last stage, so it is not
/// exempted on the first word's account.
#[test]
fn test_compound_not_exempt() {
    let out = serde_json::json!({"success": false, "exit_code": 1});
    assert!(tool_result_failed(&out, "bash", &bash("grep x | head")));
}

/// A command over the retention cap is reduced to the least text that still
/// yields its verdict. A git diff keeps its subcommand and exit flag, so the
/// folded call judges the same as the whole command; a plain command keeps its
/// word and stays a failure.
#[test]
fn test_long_command_keeps_verdict() {
    let out = serde_json::json!({"success": false, "exit_code": 1});
    let diff = format!("git diff --exit-code {}", "a".repeat(600));
    let retained = retained_command(&diff).expect("a simple command is retained");
    assert_eq!(retained, "git diff --exit-code");
    assert_eq!(
        tool_result_failed(&out, "bash", &failure_rule_input(Some(&retained))),
        tool_result_failed(&out, "bash", &bash(&diff)),
        "the folded command reports the difference the whole one reports"
    );
    let plain = format!("echo {}", "a".repeat(600));
    let retained = retained_command(&plain).expect("a simple command is retained");
    assert_eq!(retained, "echo");
    assert!(
        tool_result_failed(&out, "bash", &failure_rule_input(Some(&retained))),
        "a command word with no exit-status meaning stays a failure"
    );
}

/// A command that merely carries git's words is not a git invocation: its
/// verdict stays the one its own command word yields, whether it is long or
/// spans lines.
#[test]
fn test_non_git_keeps_verdict() {
    let out = serde_json::json!({"success": false, "exit_code": 1});
    for command in [
        format!("echo diff --exit-code {}", "a".repeat(600)),
        "echo diff --exit-code\nHEAD~1".to_string(),
    ] {
        let retained = retained_command(&command).expect("a simple command is retained");
        assert_eq!(retained, "echo");
        let folded = tool_result_failed(&out, "bash", &failure_rule_input(Some(&retained)));
        assert_eq!(
            folded,
            tool_result_failed(&out, "bash", &bash(&command)),
            "the folded command reports the verdict the whole one reports"
        );
        assert!(folded, "the command word carries no exit-status meaning");
    }
}

/// A command carrying a line break is reduced the same way, so a multi-line
/// git diff keeps the verdict its exit status carries.
#[test]
fn test_multiline_command_keeps_verdict() {
    let out = serde_json::json!({"success": false, "exit_code": 1});
    let diff = "git diff --exit-code\nHEAD~1";
    let retained = retained_command(diff).expect("a simple command is retained");
    assert_eq!(retained, "git diff --exit-code");
    assert_eq!(
        tool_result_failed(&out, "bash", &failure_rule_input(Some(&retained))),
        tool_result_failed(&out, "bash", &bash(diff)),
        "the folded command reports the difference the whole one reports"
    );
}

/// A result whose call is outside the window has nothing to consult, so
/// the plain rule applies.
#[test]
fn test_missing_call_plain_rule() {
    assert!(tool_result_failed(
        &serde_json::json!({"success": false, "exit_code": 1}),
        "",
        &Value::Null
    ));
    assert!(tool_result_failed(
        &serde_json::json!({"error": "boom"}),
        "",
        &Value::Null
    ));
}

/// An error key is a failure even when the command would be exempt: the
/// exception covers a non-zero exit, not a reported error.
#[test]
fn test_error_beats_exception() {
    assert!(tool_result_failed(
        &serde_json::json!({"error": "boom", "exit_code": 1}),
        "bash",
        &bash("grep x")
    ));
}

/// A refused call carries the marker the counts separate it by. The marker's
/// presence is the fact; the verdict inside it is not consulted here.
#[test]
fn test_refused_marker_reads() {
    assert!(tool_result_refused(&serde_json::json!({
        "error": "blocked by hook: no writes",
        "not_run": true,
        "refused": { "by": "hook", "verdict": "policy" }
    })));
    assert!(tool_result_refused(&serde_json::json!({
        "error": "rejected by user",
        "not_run": true,
        "refused": { "by": "user", "verdict": "reject" }
    })));
}

/// A refusal recorded by a later engine still reads as one: a verdict name
/// this build does not know says nothing about whether the call was refused.
#[test]
fn test_foreign_verdict_still_refused() {
    assert!(tool_result_refused(&serde_json::json!({
        "not_run": true,
        "refused": { "by": "hook", "verdict": "a later verdict" }
    })));
}

/// A call that never ran for another reason is not a refusal, and neither is
/// an execution failure.
#[test]
fn test_plain_results_are_unrefused() {
    assert!(!tool_result_refused(&serde_json::json!({
        "error": "interrupted by user",
        "not_run": true
    })));
    assert!(!tool_result_refused(
        &serde_json::json!({ "error": "boom" })
    ));
    assert!(!tool_result_refused(&serde_json::json!({ "stdout": "hi" })));
}

#[test]
fn test_hook_refusal_predicates() {
    let hook = serde_json::json!({
        "error": "blocked by hook: no writes",
        "not_run": true,
        "refused": { "by": "hook", "verdict": "policy" }
    });
    let user = serde_json::json!({
        "error": "rejected by user",
        "not_run": true,
        "refused": { "by": "user", "verdict": "reject" }
    });
    assert!(is_hook_refusal(&hook));
    assert!(!is_hook_refusal(&user));
    assert!(!is_hook_refusal(&serde_json::json!({ "error": "boom" })));
}

/// A leading cd into one directory hides the command word, but with an empty
/// stderr the trailing grep or diff still owns the exit: no match or a
/// difference is success, not failure.
#[test]
fn test_cd_grep_exit() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    assert!(!tool_result_failed(
        &out,
        "bash",
        &bash("cd /work && grep pat f")
    ));
    assert!(!tool_result_failed(
        &out,
        "bash",
        &bash("cd /work && rg pat f")
    ));
    assert!(!tool_result_failed(
        &out,
        "bash",
        &bash("cd /work && diff a b")
    ));
    assert!(!tool_result_failed(
        &out,
        "bash",
        &bash("cd /work && git diff --exit-code")
    ));
}

/// A cd-led chain may carry several stages before its trailing query, and a
/// query may end in a null redirect. With empty stderr the trailing search
/// owns the exit, while a non-query ending, a background job, a failed cd, or
/// exit 2 stays a failure.
#[test]
fn test_cd_chain_query_exit() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for command in [
        "cd /work && sed -n '1,20p' a.rs && grep -n \"x\" b.rs",
        "cd /work && grep -rn foo crates/ 2>/dev/null",
        "grep -rn foo crates/ 2>/dev/null",
        "cd /work && echo hi &>/dev/null && grep pat f",
        "cd /work && grep pat f < data",
        "cd /work && grep pat f > out",
        "cd /work && grep pat f 2>&1",
        "cd /work && grep \"a&b\" f",
        "cd /work && git status; rg missing file",
    ] {
        assert!(
            !tool_result_failed(&out, "bash", &bash(command)),
            "trailing query owns the exit: {command:?}"
        );
    }
    for command in [
        "cd /work && sed -n '1,20p' a.rs && rm b.rs",
        "cd /work && grep pat file &",
        "cd /work && grep pat f 2>/dev/null && cat missing",
        "cd \"$DIR\" && sed -n '1,2p' a.rs && grep pat f",
    ] {
        assert!(
            tool_result_failed(&out, "bash", &bash(command)),
            "stays a failure: {command:?}"
        );
    }
    let failed_cd = serde_json::json!({
        "success": false, "exit_code": 1, "stderr": "cd: no such file or directory"
    });
    assert!(tool_result_failed(
        &failed_cd,
        "bash",
        &bash("cd /missing && grep pat file")
    ));
    let exit_two = serde_json::json!({"success": false, "exit_code": 2, "stderr": ""});
    assert!(tool_result_failed(
        &exit_two,
        "bash",
        &bash("cd /work && grep pat file 2>/dev/null")
    ));
}

/// A redirection ampersand is not a background marker, and a null redirect
/// glued to a descriptor or word is not stripped as fd 2.
#[test]
fn test_redirect_ampersand_edges() {
    assert!(!has_background_ampersand("echo hi &>/dev/null"));
    assert!(!has_background_ampersand("echo hi >&2"));
    assert!(has_background_ampersand("echo hi &"));
    assert_eq!(strip_trailing_null_redirect("foo 12>/dev/null"), "foo 12");
    assert_eq!(strip_trailing_null_redirect("foo2>/dev/null"), "foo2");
    assert_eq!(
        strip_trailing_null_redirect("grep pat f 2>/dev/null"),
        "grep pat f"
    );
}

/// A leading literal cd followed by a status print and a trailing search owns
/// the search's no-match exit, the common agent shape where the last stage
/// still answers rather than fails. A dynamic cd, a non-empty stderr, a pipe,
/// or exit 2 stays a failure.
#[test]
fn test_cd_composite_query_exit() {
    let no_match = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for command in [
        "cd /ws && git rev-parse --short HEAD; grep -c EXIT= file",
        "cd /ws && echo done; grep -c hello log.txt",
        "cd /ws && git status; rg missing file",
    ] {
        assert!(
            !tool_result_failed(&no_match, "bash", &bash(command)),
            "trailing query owns the exit: {command}"
        );
    }
    for command in [
        "cd \"$DIR\" && git rev-parse; grep -c EXIT= file",
        "cd /ws && git rev-parse; grep -c EXIT= file | head",
    ] {
        assert!(
            tool_result_failed(&no_match, "bash", &bash(command)),
            "dynamic cd or pipe stays a failure: {command}"
        );
    }
    assert!(tool_result_failed(
        &serde_json::json!({"success": false, "exit_code": 1, "stderr": "boom"}),
        "bash",
        &bash("cd /ws && git rev-parse; grep -c EXIT= file")
    ));
    assert!(tool_result_failed(
        &serde_json::json!({"success": false, "exit_code": 2, "stderr": ""}),
        "bash",
        &bash("cd /ws && git rev-parse; grep -c EXIT= file")
    ));
}

/// A cd that failed writes to stderr, so its exit 1 is the cd's, not a grep
/// no-match: the call is a failure.
#[test]
fn test_cd_grep_missing_dir() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": "cd: no such file or directory"});
    assert!(tool_result_failed(
        &out,
        "bash",
        &bash("cd /missing && grep pat f")
    ));
}

/// A grep whose regex is malformed exits 2; that is a failure even after a cd.
#[test]
fn test_cd_grep_exit_two() {
    let out = serde_json::json!({"success": false, "exit_code": 2, "stderr": ""});
    assert!(tool_result_failed(
        &out,
        "bash",
        &bash("cd /work && grep '[' f")
    ));
}

/// The trailing command must itself have a semantic exit: a cat that exits 1
/// after a cd is a failure, not a no-match.
#[test]
fn test_cd_other_command() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    assert!(tool_result_failed(&out, "bash", &bash("cd /work && cat f")));
}

/// A cd whose directory is an expansion cannot be shown to have succeeded by
/// static reading, so the trailing command's exit is not read as semantic.
#[test]
fn test_cd_dynamic_dir() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    assert!(tool_result_failed(
        &out,
        "bash",
        &bash("cd $DIR && grep pat f")
    ));
}

/// A directory quoted to carry a space is still one literal directory, so the
/// trailing grep or diff still owns the exit: no match or a difference is
/// success.
#[test]
fn test_cd_quoted_dir() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for cmd in [
        "cd \"/path/with space\" && grep pat f",
        "cd '/path/with space' && diff a b",
        "cd \"a&&b\" && grep pat f",
    ] {
        assert!(
            !tool_result_failed(&out, "bash", &bash(cmd)),
            "semantic exit: {cmd:?}"
        );
    }
}

/// A quoted directory that carries an expansion is not literal, and neither is
/// one left unclosed, so the leading-cd exemption does not apply.
#[test]
fn test_cd_quoted_dynamic() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for cmd in [
        "cd \"$DIR\" && grep pat f",
        "cd \"/p/$X\" && grep pat f",
        "cd 'unclosed && grep pat f",
    ] {
        assert!(
            tool_result_failed(&out, "bash", &bash(cmd)),
            "stays a failure: {cmd:?}"
        );
    }
}

/// A tail with another command boundary is not a single simple command, so the
/// leading-cd exemption does not apply: a background job, a newline, a
/// sequence, or an extra cd token keeps the call a failure.
#[test]
fn test_cd_grep_tail_shapes() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for cmd in [
        "cd /work && grep x & false",
        "cd /work && grep x\nfalse",
        "cd /work && grep x && rm y",
        "cd /work && grep x ; rm y",
        "cd a b && grep",
        "cd \"\" && grep",
        "cd && grep",
        // A semicolon glued to the directory is a command boundary, not part of
        // one literal directory, so the cd-led exemption does not apply.
        "cd /tmp;false && grep pat f",
    ] {
        assert!(
            tool_result_failed(&out, "bash", &bash(cmd)),
            "stays a failure: {cmd:?}"
        );
    }
}

/// The background ending reads the same rule, so one finished command does not
/// count as success on the tool-result path and failure on the background path.
#[test]
fn test_cd_grep_background() {
    assert!(bash_exit_succeeded("cd /work && grep pat f", 1, ""));
    assert!(!bash_exit_succeeded(
        "cd /missing && grep pat f",
        1,
        "cd: no such file or directory"
    ));
    assert!(bash_exit_succeeded("cd /work && grep pat f", 0, ""));
}

/// A stderr stored as a block marker, or absent, is not evidence of empty text,
/// so the leading-cd exemption does not apply and the cd-failed case stays a
/// failure.
#[test]
fn test_cd_grep_marker_stderr() {
    let marker = serde_json::json!({
        "success": false, "exit_code": 1, "stderr": {"block_ref": "b1"}
    });
    assert!(tool_result_failed(
        &marker,
        "bash",
        &bash("cd /missing && grep pat f")
    ));
    let absent = serde_json::json!({"success": false, "exit_code": 1});
    assert!(tool_result_failed(
        &absent,
        "bash",
        &bash("cd /missing && grep pat f")
    ));
}

/// A non-cd chain whose trailing stage is a read-only query that exited 1 with
/// no stderr is the query's own no-match verdict, not a failure. This is the
/// 42% false-positive class: a status print or listing followed by a search
/// that found nothing.
#[test]
fn test_chain_query_exit_passes() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for cmd in [
        "git status && grep pat f",
        "ls src && rg pat",
        "cat f ; diff a b",
        "git log --oneline && grep --quiet pat f",
    ] {
        assert!(
            !tool_result_failed(&out, "bash", &bash(cmd)),
            "trailing no-match is success: {cmd:?}"
        );
    }
}

/// The exemption holds only for the query's own no-match exit and only when the
/// call is silent. exit 2 (a malformed pattern) or any stderr keeps it a
/// failure, and a trailing stage that is not a read-only query is not exempt.
#[test]
fn test_chain_query_counter_fails() {
    let two = serde_json::json!({"success": false, "exit_code": 2, "stderr": ""});
    assert!(tool_result_failed(
        &two,
        "bash",
        &bash("git status && grep '[' f")
    ));
    let noisy = serde_json::json!({"success": false, "exit_code": 1, "stderr": "warning"});
    assert!(tool_result_failed(
        &noisy,
        "bash",
        &bash("git status && grep pat f")
    ));
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    assert!(tool_result_failed(
        &out,
        "bash",
        &bash("git status && cat f")
    ));
    // A pipeline is not judged by this rule: an upstream stage can own the
    // exit, so a pipe keeps the plain verdict.
    assert!(tool_result_failed(&out, "bash", &bash("cat f | grep pat")));
}

/// A stage joined by && ahead of the trailing query must be a known read-only
/// command: a stage that can exit 1 with empty stderr short-circuits the query
/// before it runs, so the no-match exit belongs to the stage, not the query.
#[test]
fn test_chain_short_circuit_fails() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for command in [
        "cd . && false && grep x README.md",
        "grep a f1 && grep b f2",
        "echo hi && test -f f && grep x f",
        "ls src && [ -d x ] && grep pat f",
        "cd /work && rg pat && grep x f",
        "cat f && diff a b && grep x f",
        "cd /work && cargo check && grep x f",
        "cd /work && python3 script.py && grep x f",
        "echo hi & false && grep x f",
        "cat missing 2>/dev/null && grep x f",
        "sed -n '1q1' f && grep x f",
        "sed -e '1q1' f && grep x f",
        "sed -ne'1q1' f && grep x f",
        "sed -f script.sed f && grep x f",
        "echo hi 2>/dev/null > /nonexistent/f && grep x f",
    ] {
        assert!(
            tool_result_failed(&out, "bash", &bash(command)),
            "short-circuiting stage stays a failure: {command:?}"
        );
    }
}

/// Every read-only locating or display stage joined by && lets the trailing
/// query own its no-match exit, and a semicolon restarts an independent
/// segment judged by its own last stage.
#[test]
fn test_read_only_stages_pass() {
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    for command in [
        "cd /dir && sed -n '1,20p' a.rs && grep -n \"x\" b.rs 2>/dev/null",
        "git status --short && GIT_PAGER=cat git log --oneline -3 && grep pat f",
        "GIT_PAGER=cat git log --oneline && grep pat f",
        "sed --quiet '1,20p' f && grep pat f",
        "true && pwd && echo hi && printf x && grep pat f",
        "echo hi 2>&1 && grep pat f",
        "cat f && head -1 f && tail -1 f && wc -l f && nl f && stat f && grep pat f",
        "ls src && cd sub && grep pat f",
        "false ; grep pat f",
    ] {
        assert!(
            !tool_result_failed(&out, "bash", &bash(command)),
            "safe stage keeps the query verdict: {command:?}"
        );
    }
}

/// The folded path keeps a read-only chain whole, so it judges the same as the
/// live path: the two never disagree on one call.
#[test]
fn test_chain_query_retained_whole() {
    let cmd = "git status && grep pat f";
    let retained = retained_command(cmd);
    assert_eq!(retained.as_deref(), Some(cmd));
    let out = serde_json::json!({"success": false, "exit_code": 1, "stderr": ""});
    let folded = failure_rule_input(retained.as_deref());
    assert_eq!(
        tool_result_failed(&out, "bash", &folded),
        tool_result_failed(&out, "bash", &bash(cmd)),
        "folded and live verdicts agree"
    );
}

/// Chain splitting keeps separators inside quotes and refuses lines it cannot
/// split with confidence.
#[test]
fn test_chain_split_quotes() {
    assert_eq!(
        split_chain_stages("a && b ; c").map(|stages| stages.len()),
        Some(3)
    );
    assert_eq!(
        split_chain_stages("echo \"a; b\"").map(|stages| stages.len()),
        Some(1)
    );
    assert_eq!(
        split_chain_stages("echo 'a && b'").map(|stages| stages.len()),
        Some(1)
    );
    assert!(split_chain_stages("a\nb").is_none());
    assert!(split_chain_stages("echo \"a").is_none());
    assert!(split_chain_stages("echo 'a").is_none());
    assert!(!trailing_query_succeeded("a\nb", 1));
}

/// Quoted redirect signs do not count, and git global options still select
/// the status or log subcommand.
#[test]
fn test_read_only_stage_shapes() {
    assert!(!is_read_only_stage("cat f | wc -l"));
    assert!(!is_read_only_stage("cat f || true"));
    assert!(!has_shell_redirect("echo \"a > b\""));
    assert!(!has_shell_redirect("echo 'a > b'"));
    assert!(has_shell_redirect("echo a > b"));
    assert!(is_read_only_stage("git -C repo log --oneline"));
    assert!(is_read_only_stage("git --no-pager status --short"));
    assert!(!is_read_only_stage("git diff"));
    assert!(!is_read_only_stage("git"));
    assert!(is_read_only_stage("cd /work"));
    assert!(is_read_only_stage("echo hi 2>/dev/null"));
}

/// Only null and descriptor-dup redirect targets stay read-only.
#[test]
fn test_redirect_target_shapes() {
    assert!(redirects_only_to_null_or_dup("echo hi 2>/dev/null"));
    assert!(redirects_only_to_null_or_dup("echo hi > /dev/null"));
    assert!(redirects_only_to_null_or_dup("echo hi >> /dev/null"));
    assert!(redirects_only_to_null_or_dup("echo hi 2>&1"));
    assert!(redirects_only_to_null_or_dup("echo 'a > b'"));
    assert!(redirects_only_to_null_or_dup("echo \"a > b\""));
    assert!(!redirects_only_to_null_or_dup("echo hi > out"));
    assert!(!redirects_only_to_null_or_dup("echo hi >&3"));
    assert!(!redirects_only_to_null_or_dup("echo hi <<EOF"));
}

/// A sed display stage accepts range scripts and refuses scripts that can set
/// the exit status, read a script file, or edit in place.
#[test]
fn test_sed_display_shapes() {
    assert!(sed_display_only("sed -n '1,20p' f"));
    assert!(sed_display_only("sed -E -u '1,20p' f"));
    assert!(sed_display_only("sed -e'1,20p' f"));
    assert!(sed_display_only("sed --quiet '1,20p' f"));
    assert!(sed_display_only("sed --expression '1,20p' f"));
    assert!(sed_display_only("sed --expression='1,20p' f"));
    assert!(sed_display_only("sed -n -e '1,20p' -e 's/a/b/' f"));
    assert!(!sed_display_only("sed --expression='1q1' f"));
    assert!(!sed_display_only("sed --expression '1q1' f"));
    assert!(!sed_display_only("sed --expression"));
    assert!(!sed_display_only("sed --sandbox '1,20p' f"));
    assert!(!sed_display_only("sed -ne'1q1' f"));
    assert!(!sed_display_only("sed -n -e"));
    assert!(!sed_display_only("sed -l 70 '1,20p' f"));
    assert!(!sed_display_only("sed -f script.sed f"));
    assert!(!sed_display_only("sed -i.bak '1,20p' f"));
    assert!(!sed_display_only("sed"));
}
