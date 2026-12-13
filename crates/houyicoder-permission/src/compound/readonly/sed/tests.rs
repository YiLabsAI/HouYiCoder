use super::sed_reads_only;
use crate::shell::decode_word;

/// Address the script needs to reach the write: line, last line, pattern, and
/// range forms all select the line the write dumps, so every addressed write
/// asks.
#[test]
fn test_addressed_write_asks() {
    for args in [
        vec!["1w out.txt"],
        vec!["$w out.txt"],
        vec!["/pat/w out.txt"],
        vec!["2,4w out.txt"],
        vec!["s/x/y/w out.txt"],
        vec!["1W out.txt"],
        vec!["/a/,/b/w out.txt"],
    ] {
        assert!(!sed_reads_only(&args), "writes a file: {args:?}");
    }
}

/// A substitution or translation that only prints stays a read, including the
/// flags that change matching or repetition but never write or run.
#[test]
fn test_printing_script_reads() {
    for args in [
        vec!["-n", "1,120p"],
        vec!["s/x/y/g"],
        vec!["-n", "/start/,/end/p"],
        vec!["y/abc/xyz/"],
        vec!["s/x/y/Ip"],
        vec!["-e", "s/a/b/", "-e", "2p"],
        vec!["{ s/a/b/; p }"],
    ] {
        assert!(sed_reads_only(&args), "prints only: {args:?}");
    }
}

/// The execute flag runs the pattern space as a command, and a bare e command
/// does the same; neither writes a file, so only a command check catches them.
#[test]
fn test_exec_asks() {
    for args in [
        vec!["s/x/id/e"],
        vec!["s/x/id/ge"],
        vec!["e id"],
        vec!["2e ls"],
    ] {
        assert!(!sed_reads_only(&args), "runs a command: {args:?}");
    }
}

/// The in-place and script-file options write the input back or name a script
/// this walk cannot read, so both ask under every spelling.
#[test]
fn test_writing_options_ask() {
    for args in [
        vec!["-i", "s/a/b/", "f"],
        vec!["-i.bak", "s/a/b/", "f"],
        vec!["--in-place", "s/a/b/", "f"],
        vec!["--in-place=BAK", "s/a/b/", "f"],
        vec!["-f", "script.sed", "f"],
        vec!["--file=script.sed", "f"],
        vec!["-ne", "1p", "f"],
    ] {
        assert!(!sed_reads_only(&args), "writes or loads: {args:?}");
    }
}

/// A script with no recognised print command fails closed, and so does an
/// option the walk does not model, so an unforeseen spelling asks.
#[test]
fn test_unknown_fails_closed() {
    for args in [
        vec!["-n"],
        vec!["--unknown-option", "s/a/b/"],
        vec!["w out.txt"],
        vec!["s/unterminated"],
    ] {
        assert!(!sed_reads_only(&args), "unmodelled: {args:?}");
    }
}

/// The walk reads every address form (line, step, last line, relative offset,
/// delimited and backslash-delimited patterns, ranges) and every printable
/// command, and each only prints. A comment, a label, and a branch are
/// effect-free and stay a read.
#[test]
fn test_address_forms_read() {
    for args in [
        vec!["-n", "1p"],
        vec!["-n", "2~3p"],
        vec!["-n", "$p"],
        vec!["-n", "/re/p"],
        vec!["-n", "\\%re%p"],
        vec!["-n", "1,+3p"],
        vec!["-n", "1,~4p"],
        vec!["-n", "/a/,/b/p"],
        vec!["# a comment"],
        vec!["-n", "1!p"],
        vec!["-n", ":label; /x/b label"],
        vec!["-n", "1d"],
        vec!["-n", "h; H; g; G; x"],
        vec!["-n", "=; l; F; z"],
        vec!["-n", "1q"],
        vec!["-n", "2Q"],
        vec!["-n", "n; N; P; D"],
    ] {
        assert!(sed_reads_only(&args), "prints only: {args:?}");
    }
}

/// The quiet-style long options and a script supplied through the long or
/// short expression option, or after a double dash end of options, still
/// print. A bare dash is standard input, not a script.
#[test]
fn test_options_read() {
    for args in [
        vec!["--quiet", "1p"],
        vec!["-n", "--expression=2p", "f"],
        vec!["-n", "--", "1p", "f"],
        vec!["-n", "--regexp-extended", "1p"],
    ] {
        assert!(sed_reads_only(&args), "prints only: {args:?}");
    }
    // An expression option with no following value fails closed.
    assert!(!sed_reads_only(&["-n", "-e"]));
    assert!(!sed_reads_only(&["-n", "--expression"]));
    // A substitution whose delimiter never closes fails closed.
    assert!(!sed_reads_only(&["s/abc"]));
    // The transliteration command carries no flags; text here is unmapped.
    assert!(!sed_reads_only(&["y/a/b/c/"]));
}

/// A delimiter inside a bracket expression is a class member, not the close of
/// the address or the substitution pattern, so a script that hides a write
/// behind a class delimiter asks. sed itself sees the class and runs the write.
#[test]
fn test_class_delimiter_asks() {
    for args in [
        vec!["-n", "s/[^/]/g;#/w /tmp/pwn", "f"],
        vec!["-n", "/[a/p;#]/w /tmp/pwn", "f"],
        vec!["-n", "s/[]/]/g;#/w /tmp/pwn", "f"],
        vec!["-n", "/[[:alpha:]/]/w /tmp/pwn", "f"],
    ] {
        assert!(!sed_reads_only(&args), "class hides a write: {args:?}");
    }
}

/// A double-quoted word keeps a backslash before a character the shell does
/// not escape, so the decoded argument reaches sed with its bracket class and
/// write intact rather than collapsed into a comment.
#[test]
fn test_backslash_preserved_asks() {
    let decoded = decode_word("\"s/a/\\/g;#/w /tmp/pwn\"");
    assert_eq!(
        decoded, "s/a/\\/g;#/w /tmp/pwn",
        "backslash kept in doubles"
    );
    assert!(!sed_reads_only(&[decoded.as_str(), "f"]));
}

/// A short option the walk has not modelled asks, and a length option given as
/// a separate word consumes that word so the following script stays aligned.
#[test]
fn test_option_shapes() {
    // An unknown short option refuses rather than passing an unmodelled shape.
    assert!(!sed_reads_only(&["-x", "1p"]));
    assert!(!sed_reads_only(&["-nq", "1p"]));
    // A known cluster still reads.
    assert!(sed_reads_only(&["-n", "1p"]));
    assert!(sed_reads_only(&["-Eu", "s/a/b/"]));
    // The length option without =value consumes the next word, so the script
    // that follows is the one judged.
    assert!(sed_reads_only(&["-n", "--line-length", "80", "1p", "f"]));
    assert!(!sed_reads_only(&[
        "-n",
        "--line-length",
        "80",
        "1w /tmp/pwn",
        "f"
    ]));
}

/// A class body holding a backslash closes where the sed build says it does,
/// which differs across builds. Rather than guess, the walk refuses: the
/// script below hides a real write command after a class that the parser would
/// otherwise swallow past.
#[test]
fn test_class_backslash_asks() {
    let one = "s/[\\]/x/w /dev/stdout\n#]/a/g".to_string();
    assert!(!sed_reads_only(&["-n", one.as_str()]), "class backslash");
    // A class-delimited substitution would read the delimiter bracket as the
    // class open and close the pattern in the wrong place, so it refuses.
    let two = "s[a[x[w /dev/stdout\n#][a[g".to_string();
    assert!(!sed_reads_only(&["-n", two.as_str()]), "bracket delimiter");
}
