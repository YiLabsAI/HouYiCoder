//! Whether a network call sends local work out rather than only reading. This
//! decides the tier a network ask carries: a send never auto-approves, a plain
//! read may. Fail-closed: a command that reaches the network is a send unless
//! it is a form this module positively recognizes as a read.

use crate::pipeline::detection::{reaches_network, word_refs};
use crate::shell::{ShellCommand, canonical_scan, program_name};

use super::gh::gh_reads_only;

/// Whether the network call sends local work out rather than only reading.
///
/// Fail-closed: every command that reaches the network is treated as a send
/// unless it is a form this walk recognizes as a plain read (a git fetch,
/// clone, or pull, a request program that carries no body or upload flag, or a
/// read-only GitHub query). A tool not positively recognized as a read (a raw
/// socket client, a remote shell, a transfer, a forced push) counts as a send,
/// so a countdown that lands on yes-once can never publish the user's work.
pub(super) fn egress_sends_work(content: &str) -> bool {
    let scan = canonical_scan(content);
    scan.commands()
        .iter()
        .filter(|command| reaches_network(command))
        .any(|command| !is_proven_read(command))
}

/// Whether a command that reaches the network is a plain read: a git fetch,
/// clone, or pull, a request program with no body or upload flag, or a
/// read-only GitHub query.
fn is_proven_read(command: &ShellCommand) -> bool {
    if let Some((sub, _)) = command.git_subcommand() {
        return matches!(
            sub.to_ascii_lowercase().as_str(),
            "fetch" | "clone" | "pull" | "ls-remote"
        );
    }
    // The program name is the last path segment, so a request made through a
    // full path such as /usr/bin/curl is read the same as the bare name.
    match program_name(command.program()) {
        "curl" | "wget" => !request_sends_data(command) && !carries_credential_header(command),
        "gh" => gh_reads_only(&word_refs(command.args())),
        _ => false,
    }
}

/// Whether a request carries a credential in its arguments: an Authorization
/// header, a bearer token, basic-auth user and password, or a token flag. A
/// read that ships a live secret out is treated as a send, so it never counts
/// down. The Authorization value is matched by name because the token itself
/// is an expansion the scan cannot read.
fn carries_credential_header(command: &ShellCommand) -> bool {
    // A header flag only carries a credential when its value is auth; a plain
    // Accept is not one. A user or token flag carries a secret in its value
    // whether that value is glued to the flag or stands as the next word.
    const HEADER_FLAGS: &[&str] = &["-h", "--header"];
    const SECRET_FLAGS: &[&str] = &["-u", "--user", "--oauth2-bearer", "--proxy-user"];
    let args = command.args();
    for (index, word) in args.iter().enumerate() {
        let lower = word.to_ascii_lowercase();
        if lower.contains("authorization:") || lower.contains("bearer ") {
            return true;
        }
        // A user or token flag carries its secret in the value glued to it
        // (shorts like -uuser:pass, longs like --user=user:pass) or in the
        // next word. The flag alone is enough: the value ships out either way.
        if SECRET_FLAGS.iter().any(|flag| flag_present(&lower, flag)) {
            return true;
        }
        // A header flag carries a credential only when its value is auth.
        if HEADER_FLAGS.iter().any(|flag| flag_present(&lower, flag)) {
            let value = glued_value(&lower)
                .or_else(|| args.get(index + 1).map(String::as_str))
                .unwrap_or("")
                .to_ascii_lowercase();
            if value.contains("authorization:") || value.contains("bearer ") {
                return true;
            }
        }
    }
    false
}

/// Whether a lowercased argument carries the given flag, either exactly or with
/// its value glued on through an equals, a colon, or (for a short flag) directly
/// after the letter.
fn flag_present(lower: &str, flag: &str) -> bool {
    if lower == flag {
        return true;
    }
    let Some(rest) = lower.strip_prefix(flag) else {
        return false;
    };
    rest.starts_with('=') || rest.starts_with(':') || (!flag.starts_with("--") && !rest.is_empty())
}

/// The value glued to a flag inside one argument, after an equals or a colon.
fn glued_value(lower: &str) -> Option<&str> {
    lower.split_once(['=', ':']).map(|(_, value)| value)
}

/// Whether a request program's arguments carry a body, a form, an upload, a
/// json payload, or a write method. The short flags are curl's; wget spells
/// every data option as a long flag, and its short letters mean other things (a
/// timeout, a retry count, debug), so it takes none of curl's.
pub(in crate::pipeline) fn request_sends_data(command: &ShellCommand) -> bool {
    const SHORT: &[&str] = &["-X", "-d", "-F", "-T"];
    const LONG: &[&str] = &["--request", "--data", "--form", "--upload-file", "--json"];
    const WGET_LONG: &[&str] = &[
        "--method",
        "--post-data",
        "--post-file",
        "--body-data",
        "--body-file",
    ];
    let wget = program_name(command.program()) == "wget";
    let short: &[&str] = if wget { &[] } else { SHORT };
    let long: &[&str] = if wget { WGET_LONG } else { LONG };
    command.args().iter().any(|word| {
        short.iter().any(|flag| {
            word == flag || (word.starts_with(flag) && !flag.eq_ignore_ascii_case(word))
        }) || long
            .iter()
            .any(|flag| word.to_ascii_lowercase().starts_with(flag))
    })
}
