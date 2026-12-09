//! Whether a network call sends local work out rather than only reading. This
//! decides the tier a network ask carries: a send never auto-approves, a plain
//! read may. Fail-closed: a command that reaches the network is a send unless
//! it is a form this module positively recognizes as a read.

use crate::pipeline::detection::{reaches_network, word_refs};
use crate::shell::{ShellCommand, canonical_scan};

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
            "fetch" | "clone" | "pull"
        );
    }
    match command.program() {
        "curl" | "wget" => !request_sends_data(command),
        "gh" => gh_reads_only(&word_refs(command.args())),
        _ => false,
    }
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
    let wget = command.program() == "wget";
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
