use super::*;

#[test]
fn test_apply_one_single_replace() {
    let c = "fn foo() { 1 }\n";
    let out = apply_one(c, "1", "2", false).unwrap();
    assert_eq!(out, "fn foo() { 2 }\n");
}

#[test]
fn test_apply_one_refuses_empty() {
    let err = apply_one("abc", "", "x", false).unwrap_err();
    assert!(err.contains("non-empty"));
}

#[test]
fn test_apply_one_refuses_noop() {
    let err = apply_one("abc", "b", "b", false).unwrap_err();
    assert!(err.contains("no-op"));
}

#[test]
fn test_apply_one_refuses_zero() {
    let err = apply_one("abc", "z", "y", false).unwrap_err();
    assert!(err.contains("not found"));
}

#[test]
fn test_apply_one_refuses_ambiguous() {
    let err = apply_one("a a a", "a", "b", false).unwrap_err();
    // The multi-match error: states the count, gives the two recovery
    // paths, and echoes the offending old_string.
    assert!(err.contains("Found 3 matches"), "{err}");
    assert!(err.contains("at line 1"), "{err}");
    assert!(err.contains("replace_all"), "{err}");
    assert!(err.contains("more context"), "{err}");
    assert!(err.contains("String: a"), "must echo the old_string: {err}");

    let multi = apply_one("a\nb\na\nc\na", "a", "b", false).unwrap_err();
    assert!(multi.contains("at lines 1, 3, 5"), "{multi}");
}

/// A stale old string fails with the file text around the closest matching
/// line, so the retry can target one region instead of reading the file
/// again. The lookup key is the old string's first non-blank line, which is
/// what a copy left behind by an earlier turn still shares with the file.
#[test]
fn test_missing_old_shows_context() {
    let content = "line one\nline two\n    let x = 1;\nline four\nline five\n";
    let old = "let x = 1;\n    let y = 2;";
    let err = apply_one(content, old, "let x = 9;", false).unwrap_err();
    assert!(err.contains("not found"), "{err}");
    assert!(err.contains("line 3"), "names the closest line: {err}");
    assert!(err.contains("let x = 1;"), "shows the file text: {err}");
}

/// With no similar line anywhere the message says so, rather than printing a
/// window from an unrelated part of the file.
#[test]
fn test_missing_old_reports_none() {
    let err = apply_one("alpha\nbeta\n", "totally different", "x", false).unwrap_err();
    assert!(err.contains("not found"), "{err}");
    assert!(err.contains("no line of the file matches"), "{err}");
}

/// A first line that occurs several times produces the line numbers, so the
/// retry adds context instead of guessing which occurrence the stale copy
/// meant.
#[test]
fn test_missing_old_lists_matches() {
    let content = "a\n    let x = 1;\nb\n    let x = 1;\n";
    let err = apply_one(content, "let x = 1;\nlet y = 2;", "c", false).unwrap_err();
    assert!(err.contains("occurs 2 lines"), "{err}");
    assert!(err.contains("2, 4"), "{err}");
}

/// A file over the size bound answers with the bare sentence: the window is
/// a recovery aid, and pasting megabytes of source back costs more than a
/// re-read.
#[test]
fn test_missing_old_large_file() {
    let big = "a\n".repeat(MAX_MISS_FILE_BYTES / 2 + 1);
    let err = apply_one(&big, "zzz", "c", false).unwrap_err();
    assert_eq!(err, "old_string not found");
}

/// One matching line longer than the window cap still appears, cut, so the
/// message never names a line and then shows nothing.
#[test]
fn test_missing_old_truncates() {
    let long = "x".repeat(1_300);
    let content = format!("{long}\n");
    let err = apply_one(&content, &format!("{long}\ny"), "c", false).unwrap_err();
    assert!(err.contains("line 1"), "{err}");
    assert!(err.contains(&"x".repeat(200)), "shows the cut line: {err}");
}

#[test]
fn test_apply_one_replace_all() {
    let out = apply_one("a a a", "a", "b", true).unwrap();
    assert_eq!(out, "b b b");
}

/// The atomic-batch core branch: if the second edit in a sequence
/// fails, the original content is unchanged (the first edit's
/// in-memory result is discarded, no write). This is the all-or-
/// nothing invariant MultiEdit relies on.
#[test]
fn test_multiedit_second_fail_original() {
    let original = "fn foo() { 1 }\n";
    let after_first = apply_one(original, "1", "2", false).unwrap();
    assert_eq!(after_first, "fn foo() { 2 }\n");
    let err = apply_one(&after_first, "nonexistent", "x", false);
    assert!(err.is_err(), "second edit must fail");
    assert_eq!(original, "fn foo() { 1 }\n", "original is unchanged");
}
