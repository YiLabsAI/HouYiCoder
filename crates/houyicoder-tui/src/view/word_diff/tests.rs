use super::*;

#[test]
fn test_single_token_change() {
    // "let x = 1" → "let x = 2": only the "1"/"2" token changes; the rest
    // is an equal run. Parts include a removed "1" + added "2".
    let parts = word_diff("let x = 1", "let x = 2");
    let removed: Vec<_> = parts.iter().filter(|p| p.removed).collect();
    let added: Vec<_> = parts.iter().filter(|p| p.added).collect();
    assert_eq!(removed.len(), 1);
    assert_eq!(added.len(), 1);
    assert_eq!(removed[0].value, "1");
    assert_eq!(added[0].value, "2");
}

#[test]
fn test_covers_full_line() {
    // Parts concatenated reconstruct the old line (equal + removed) and
    // the new line (equal + added).
    let parts = word_diff("fn foo(a: i32)", "fn foo(a: u32)");
    let old_rebuilt: String = parts
        .iter()
        .filter(|p| !p.added)
        .map(|p| p.value.as_str())
        .collect();
    let new_rebuilt: String = parts
        .iter()
        .filter(|p| !p.removed)
        .map(|p| p.value.as_str())
        .collect();
    assert_eq!(old_rebuilt, "fn foo(a: i32)");
    assert_eq!(new_rebuilt, "fn foo(a: u32)");
}

/// A brace group that one side keeps inside an import statement and the
/// other side drops: the equal tokens on both sides must move together so
/// the rebuilt old and new lines each still spell themselves.
#[test]
fn test_word_diff_preserves_text() {
    let pairs = [
        (
            "use houyicoder_context::{SessionEvent, SessionLogEntry};",
            "use houyicoder_context::SessionEvent;",
        ),
        (
            "use houyicoder_context::SessionEvent;",
            "use houyicoder_context::{SessionEvent, SessionLogEntry};",
        ),
    ];
    for (old, new) in pairs {
        let parts = word_diff(old, new);
        let old_rebuilt: String = parts
            .iter()
            .filter(|p| !p.added)
            .map(|p| p.value.as_str())
            .collect();
        let new_rebuilt: String = parts
            .iter()
            .filter(|p| !p.removed)
            .map(|p| p.value.as_str())
            .collect();
        assert_eq!(old_rebuilt, old);
        assert_eq!(new_rebuilt, new);
    }
}

#[test]
fn test_identical_all_equal() {
    let parts = word_diff("same line", "same line");
    assert!(parts.iter().all(|p| !p.added && !p.removed));
    let joined: String = parts.iter().map(|p| p.value.as_str()).collect();
    assert_eq!(joined, "same line");
}

#[test]
fn test_empty_sides() {
    // Pure insertion: every part added, concatenated = the text.
    let parts = word_diff("", "new line");
    assert!(parts.iter().all(|p| p.added && !p.removed));
    let joined: String = parts.iter().map(|p| p.value.as_str()).collect();
    assert_eq!(joined, "new line");
    // Pure deletion: every part removed.
    let parts = word_diff("old line", "");
    assert!(parts.iter().all(|p| p.removed && !p.added));
    let joined: String = parts.iter().map(|p| p.value.as_str()).collect();
    assert_eq!(joined, "old line");
}

/// Two calls differ only by one dropped argument. Whatever boundary the trim
/// picks, the parts must still rebuild both lines exactly and leave the
/// surviving text a parenthesis-balanced expression.
#[test]
fn test_dropped_argument_rebuilds() {
    let old = "    cmd.arg(&self.shell).arg(\"-c\").arg(&command);";
    let new = "    cmd.arg(\"-c\").arg(&command);";
    let parts = word_diff(old, new);
    let old_rebuilt: String = parts
        .iter()
        .filter(|p| !p.added)
        .map(|p| p.value.as_str())
        .collect();
    let new_rebuilt: String = parts
        .iter()
        .filter(|p| !p.removed)
        .map(|p| p.value.as_str())
        .collect();
    assert_eq!(old_rebuilt, old, "the removed side rebuilds the old line");
    assert_eq!(new_rebuilt, new, "the added side rebuilds the new line");
    let removed: String = parts
        .iter()
        .filter(|p| p.removed)
        .map(|p| p.value.as_str())
        .collect();
    assert_eq!(
        removed, "&self.shell).arg(",
        "only tokens the diff marked gone are removed"
    );
    let added: String = parts
        .iter()
        .filter(|p| p.added)
        .map(|p| p.value.as_str())
        .collect();
    assert!(added.is_empty(), "no token is added: {added:?}");
    let kept: String = parts
        .iter()
        .filter(|p| !p.removed)
        .map(|p| p.value.as_str())
        .collect();
    assert!(
        kept.matches('(').count() == kept.matches(')').count(),
        "the surviving text is parenthesis-balanced: {kept:?}"
    );
}
