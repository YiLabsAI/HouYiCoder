use super::*;

#[test]
fn test_detect_commit_sha() {
    let operation = detect_git_operation("git commit -m x", "[main abc1234] x\n 1 file changed");
    assert_eq!(
        operation.commit.as_ref().map(|(s, _)| s.as_str()),
        Some("abc123")
    );
}

#[test]
fn test_detect_commit_amend() {
    let operation = detect_git_operation("git commit --amend", "[main def5678] x");
    assert_eq!(
        operation.commit.as_ref().map(|(_, k)| *k),
        Some(CommitKind::Amended)
    );
}

#[test]
fn test_detect_cherry_pick() {
    let operation = detect_git_operation("git cherry-pick abc", "[feature 111aaa] x");
    assert_eq!(
        operation.commit.as_ref().map(|(_, k)| *k),
        Some(CommitKind::CherryPicked)
    );
}

#[test]
fn test_detect_push_branch() {
    let operation = detect_git_operation(
        "git push",
        "To github.com:o/r.git\n   abc..def  main -> main",
    );
    assert_eq!(operation.push.as_deref(), Some("main"));
}

#[test]
fn test_detect_pr_create() {
    let operation = detect_git_operation("gh pr create", "https://github.com/owner/repo/pull/42");
    let pr = operation.pr.expect("pr");
    assert_eq!(pr.number, 42);
    assert_eq!(pr.action, PrAction::Created);
}

#[test]
fn test_detect_pr_merge_text() {
    let operation = detect_git_operation("gh pr merge 42", "Merged pull request owner/repo#42");
    let pr = operation.pr.expect("pr");
    assert_eq!(pr.number, 42);
    assert_eq!(pr.action, PrAction::Merged);
}

#[test]
fn test_detect_merge_ref() {
    let operation = detect_git_operation("git merge feature", "Fast-forward");
    assert_eq!(
        operation.branch.as_ref().map(|(r, _)| r.as_str()),
        Some("feature")
    );
    assert_eq!(
        operation.branch.as_ref().map(|(_, a)| *a),
        Some(BranchAction::Merged)
    );
}

#[test]
fn test_detect_rebase_ref() {
    let operation = detect_git_operation("git rebase main", "Successfully rebased");
    assert_eq!(
        operation.branch.as_ref().map(|(r, _)| r.as_str()),
        Some("main")
    );
    assert_eq!(
        operation.branch.as_ref().map(|(_, a)| *a),
        Some(BranchAction::Rebased)
    );
}

#[test]
fn test_is_git_operation_classifies() {
    assert!(is_git_operation_command("git commit -m x"));
    assert!(is_git_operation_command("git -c k=v push"));
    assert!(is_git_operation_command("gh pr create"));
    assert!(!is_git_operation_command("git log"));
    assert!(!is_git_operation_command("ls -la"));
}

#[test]
fn test_log_no_false_commit() {
    // A SHA in git log output does not make a non-commit command a commit.
    let operation = detect_git_operation("git log", "[main abc1234] old commit");
    assert!(operation.commit.is_none());
}

#[test]
fn test_grep_skips_git_verb() {
    let cmd = r#"ps -ax | grep -E "check_code|run_tests|git commit" | grep -v grep | wc -l"#;
    assert!(!is_git_operation_command(cmd));
    assert!(detect_git_operation(cmd, "1").is_empty());
}

#[test]
fn test_echo_skips_git_verb() {
    assert!(!is_git_operation_command(r#"echo "git commit -m x""#));
    assert!(!is_git_operation_command(r#"echo "gh pr create""#));
}

#[test]
fn test_log_grep_skips_git() {
    assert!(!is_git_operation_command(r#"git log --grep="git commit""#));
    assert!(!is_git_operation_command(r#"rg "gh pr create""#));
}

#[test]
fn test_chained_commit_ok() {
    assert!(is_git_operation_command("cd /repo && git commit -m x"));
}

#[test]
fn test_env_prefix_commit() {
    let cmd = "GIT_AUTHOR_NAME=a git -C /repo -c commit.gpgsign=false commit -m x";
    assert!(is_git_operation_command(cmd));
}

#[test]
fn test_amend_not_in_message() {
    let operation = detect_git_operation(
        r#"git commit -m "fix amend bug""#,
        "[main abc123] fix amend bug",
    );
    assert_eq!(
        operation.commit.as_ref().map(|(_, k)| *k),
        Some(CommitKind::Committed)
    );
}

#[test]
fn test_push_empty_output() {
    let operation = detect_git_operation("git push", "Everything up-to-date\n");
    assert!(operation.is_empty());
}

#[test]
fn test_merge_empty_output() {
    let operation = detect_git_operation("git merge main", "Already up to date.\n");
    assert!(operation.is_empty());
}

#[test]
fn test_comment_with_apostrophe() {
    let cmd = "# Don't skip hooks\ngit commit -m \"fix\"";
    assert!(is_git_operation_command(cmd));
}

#[test]
fn test_comment_with_semicolon() {
    let cmd = "# check status; git commit if needed\ngit log -1";
    assert!(!is_git_operation_command(cmd));
}

#[test]
fn test_redirect_not_split() {
    let cmd = "git rebase main 2>&1";
    assert!(is_git_operation_command(cmd));
    let operation = detect_git_operation(cmd, "Successfully rebased and updated.\n");
    assert_eq!(
        operation.branch.as_ref().map(|(r, _)| r.as_str()),
        Some("main"),
        "ref parsed past the redirect, not 2>: {:?}",
        operation.branch
    );
}

#[test]
fn test_redirect_amend() {
    let cmd = "git commit 2>&1 --amend -m \"x\"";
    assert!(is_git_operation_command(cmd));
    let operation = detect_git_operation(cmd, "[main abc123] x\n");
    assert_eq!(
        operation.commit.as_ref().map(|(_, k)| *k),
        Some(CommitKind::Amended)
    );
}

#[test]
fn test_subshell_parens() {
    assert!(is_git_operation_command("(git commit -m x)"));
    assert!(is_git_operation_command("(git push)"));
}

#[test]
fn test_rebase_redirect_no_ref() {
    let cmd = "git rebase --continue 2>&1";
    assert!(is_git_operation_command(cmd));
    let operation = detect_git_operation(cmd, "Successfully rebased and updated.\n");
    assert_eq!(
        operation.branch, None,
        "rebase --continue with redirect must not parse 2> as ref: {:?}",
        operation.branch
    );
}

#[test]
fn test_trailing_comment_no_leak() {
    let cmd = "git rebase --continue # fix conflict";
    let operation = detect_git_operation(cmd, "Successfully rebased and updated.\n");
    assert_eq!(
        operation.branch, None,
        "trailing comment must not leak # as ref: {:?}",
        operation.branch
    );

    let cmd_amend = "git commit -m \"fix\" # not --amend";
    let op_amend = detect_git_operation(cmd_amend, "[main abc123] fix\n");
    assert_eq!(
        op_amend.commit.as_ref().map(|(_, k)| *k),
        Some(CommitKind::Committed),
        "trailing comment must not leak --amend flag"
    );
}
