//! How a git invocation's reach is classified: printing help, a push to a local
//! path, and the ssh command a segment sets. These read the parsed argument list
//! of one git call, apart from the scan that produces it.

use crate::compound::shell_word_spans;
use crate::shell::long_option_matches;

/// Whether a git invocation only prints its own help. A -h or --help flag
/// prints text and touches no ref or file, so it is not a network call and not
/// a checkpoint. Only the flag forms count: a bare word help is a legitimate
/// branch, tag, message value, or remote name, so matching it would wave those
/// real writes through. The help subcommand itself is the subcommand slot, not
/// an argument reached here.
pub(crate) fn git_prints_help(args: &[String]) -> bool {
    let mut after_separator = false;
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if after_separator {
            continue;
        }
        if arg == "--" {
            after_separator = true;
            continue;
        }
        if arg == "-h" || arg == "--help" || arg.starts_with("--help=") {
            return true;
        }
        // An option that takes its value as the next argument: that value is
        // not a flag, so it is skipped rather than read as a help request.
        if option_takes_next_value(arg) {
            skip_next = true;
        }
    }
    false
}

/// The value assigned to a leading git ssh command variable in a segment, if
/// any. Both the spelled-out name and the short alias count. The value is
/// returned with its surrounding quotes trimmed so the keepalive check reads
/// the program and its flags, not the quoting.
pub(crate) fn git_ssh_command_value(segment: &str) -> Option<&str> {
    for raw in shell_word_spans(segment) {
        if let Some((lhs, value)) = raw.split_once('=')
            && (lhs.eq_ignore_ascii_case("GIT_SSH_COMMAND") || lhs.eq_ignore_ascii_case("GIT_SSH"))
        {
            return Some(value.trim_matches(['\'', '"']));
        }
    }
    None
}

/// Whether a git push reaches the network. A push whose destination is a plain
/// local path moves refs between trees on this machine, so nothing leaves. Any
/// other push names a configured remote or a host, so it reaches the network.
///
/// The destination is the first word after the push subcommand that is neither
/// a flag nor a refspec. A refspec carries a colon (source:destination), so it
/// is told apart from a path; a bare remote name has no path syntax and is read
/// as a remote. Only a path that begins like a local path counts as local.
pub(crate) fn git_push_reaches_network(args: &[String]) -> bool {
    // A destination override names something the user chose in place of the
    // configured remote, so it is treated as reaching out no matter how the
    // value reads or where it sits. --repo names a destination, and
    // --receive-pack and --exec name a program that runs on the far side. Each
    // accepts an unambiguous abbreviation, so it is matched by option name.
    // This scan covers the whole argument list because git honors these after
    // the repository operand too.
    if args.iter().any(|arg| {
        long_option_matches(arg, "repo")
            || long_option_matches(arg, "receive-pack")
            || long_option_matches(arg, "exec")
    }) {
        return true;
    }
    let mut skip_next = false;
    let mut after_separator = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if after_separator {
            // After the separator everything is positional, so the option
            // scan does not apply and the destination check runs on it.
            if arg.starts_with('+') || arg.contains(':') {
                continue;
            }
            return !is_local_git_destination(arg);
        }
        if arg == "--" {
            after_separator = true;
            continue;
        }
        if arg.starts_with('-') {
            if option_takes_next_value(arg) {
                skip_next = true;
            }
            continue;
        }
        // A refspec names a source and a destination, neither a host; the
        // remote is the word before it, so this is not the destination.
        if arg.starts_with('+') || arg.contains(':') {
            continue;
        }
        return !is_local_git_destination(arg);
    }
    // No explicit destination: git uses the configured upstream remote.
    true
}

/// Whether an option takes its value as the next argument rather than glued
/// with an equals sign. A glued value (--option=value) does not consume the
/// next argument, so the scan continues past it. Covers the value-taking
/// options git push and the commit family accept in space-separated form.
fn option_takes_next_value(arg: &str) -> bool {
    if arg.contains('=') {
        return false;
    }
    // A short option cluster (-am, -amF) consumes the next argument only when
    // the first value-taking character is the last one; characters after it
    // are its glued value, so the next argument is a positional.
    if let Some(cluster) = arg.strip_prefix('-') {
        if cluster.is_empty() || cluster.starts_with('-') {
            // A long option or a bare dash is handled below.
        } else {
            const VALUE_SHORT: &str = "omcCSFt";
            for (i, c) in cluster.char_indices() {
                if VALUE_SHORT.contains(c) {
                    return i == cluster.len() - 1;
                }
            }
            return false;
        }
    }
    long_option_matches(arg, "push-option")
        || long_option_matches(arg, "message")
        || long_option_matches(arg, "gpg-sign")
        || long_option_matches(arg, "repo")
        || long_option_matches(arg, "receive-pack")
        || long_option_matches(arg, "exec")
        || long_option_matches(arg, "author")
        || long_option_matches(arg, "reedit-message")
        || long_option_matches(arg, "file")
        || long_option_matches(arg, "date")
        || long_option_matches(arg, "cleanup")
        || long_option_matches(arg, "template")
        || long_option_matches(arg, "trailer")
}

/// Whether a git destination is a plain local path rather than a host or a URL.
/// A protocol scheme, a user@host spelling, or a host:path spelling names a
/// remote; a filesystem path names something on this machine. A refspec colon
/// is filtered before this is called, so a bare colon here reads as a host
/// separator, which is the safe reading.
fn is_local_git_destination(dest: &str) -> bool {
    if let Some(rest) = dest.strip_prefix("file://") {
        return !rest.contains("://")
            && (rest.starts_with('/') || rest.starts_with('.') || rest.starts_with('~'));
    }
    if dest.contains("://") || dest.contains("::") || dest.starts_with("git@") {
        return false;
    }
    // A host:path spelling carries a colon with no leading slash before it.
    // A Windows drive path (C:\...) also carries one, so it is not counted.
    if let Some(colon) = dest.find(':') {
        let (host, _) = dest.split_at(colon);
        let windows_drive = host.len() == 1 && host.as_bytes()[0].is_ascii_alphabetic();
        if !windows_drive
            && !host.starts_with('/')
            && !host.starts_with('.')
            && !host.starts_with('~')
        {
            return false;
        }
    }
    dest.starts_with('/')
        || dest.starts_with('.')
        || dest.starts_with('~')
        || dest.starts_with("$TMPDIR")
        || dest.starts_with("${TMPDIR}")
}
