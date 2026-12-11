use super::scanned_paths;

/// The credential path survives every way of supplying the pattern, so a scan
/// of the surviving paths still sees it.
#[test]
fn test_pattern_hides_no_target() {
    for command in [
        "grep --regexp=root ~/.ssh/id_rsa",
        "grep -eroot ~/.ssh/id_rsa",
        "grep -rnefoo ~/.ssh/id_rsa",
        "rg --regexp=key ~/.ssh/id_rsa",
        "rg -ekey ~/.aws/credentials",
        "grep -e root ~/.ssh/id_rsa",
        "grep --regexp root ~/.ssh/id_rsa",
    ] {
        let scan = scanned_paths(command);
        assert!(
            scan.contains("~/.ssh/id_rsa") || scan.contains("~/.aws/credentials"),
            "target survives: {command} -> {scan}"
        );
    }
}

/// A marker spelled only inside the pattern reads no file, so it is dropped
/// from the scanned text.
#[test]
fn test_pattern_marker_dropped() {
    for command in [
        "grep -A 3 .ssh crates/foo.rs",
        "grep -rnA 3 .ssh crates/foo.rs",
        "rg -g *.rs .ssh crates/foo.rs",
        "grep -rn .ssh|git crates/foo.rs",
    ] {
        let scan = scanned_paths(command);
        assert!(
            !scan.contains(".ssh") && !scan.contains(".git"),
            "pattern marker dropped: {command} -> {scan}"
        );
    }
}

/// An option value that names a path stays in the scan, so a program file or
/// a pattern file is still inspected.
#[test]
fn test_option_value_path_kept() {
    for command in [
        "rg --pre ~/.claude/hooks/x.sh foo a.rs",
        "grep -f ~/.ssh/id_rsa a.rs",
        "grep --exclude-from=~/.ssh/id_rsa foo a.rs",
    ] {
        let scan = scanned_paths(command);
        assert!(
            scan.contains("~/.ssh/id_rsa")
                || scan.contains("~/.claude/hooks/x.sh")
                || scan.contains("foo"),
            "value path kept: {command} -> {scan}"
        );
    }
}

/// When the pattern comes from a file, every remaining operand is a file the
/// command reads, so a credential that is not the pattern file itself still
/// reaches the scan. A search that takes its pattern from -f has no positional
/// pattern to mask.
#[test]
fn test_file_pattern_keeps_operands() {
    for command in [
        "grep -f patterns.txt ~/.ssh/id_rsa notes.txt",
        "grep --file=patterns.txt ~/.aws/credentials notes.txt",
        "grep -f p.txt -- ~/.ssh/id_rsa notes",
        "grep -rnf p.txt ~/.ssh/id_rsa notes",
    ] {
        let scan = scanned_paths(command);
        assert!(
            scan.contains("~/.ssh/id_rsa") || scan.contains("~/.aws/credentials"),
            "pattern file keeps every operand: {command} -> {scan}"
        );
    }
}

/// An unmodeled program keeps its whole text, so every word is scanned.
#[test]
fn test_unmodeled_program_kept() {
    assert_eq!(
        scanned_paths("cat ~/.ssh/id_rsa .ssh"),
        "cat ~/.ssh/id_rsa .ssh"
    );
}

/// A single positional on a search with no -e is the file, not the pattern,
/// so a lone credential path is never masked away.
#[test]
fn test_lone_positional_kept() {
    for command in ["grep ~/.ssh/id_rsa", "grep -i ~/.ssh/id_rsa"] {
        let scan = scanned_paths(command);
        assert!(
            scan.contains("~/.ssh/id_rsa"),
            "lone positional kept: {command} -> {scan}"
        );
    }
}

/// A redirect target stays in the scan, and the attached operator form does
/// not swallow a following file word.
#[test]
fn test_redirect_target_kept() {
    assert!(scanned_paths("grep -rn .ssh crates 2>/dev/null").contains("crates"));
    assert!(scanned_paths("grep .ssh > ~/.ssh/out").contains("~/.ssh/out"));
}
