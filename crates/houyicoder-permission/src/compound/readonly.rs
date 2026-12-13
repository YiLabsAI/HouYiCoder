//! Read-only classification for a compound command: which command tokens only
//! read, and which argument forms make one of them write instead. Split from
//! the attestability scan because the two answer different questions — that one
//! asks whether the shell syntax hides a write, this one whether the command
//! itself is a reader — and because the per-command argument rules grow on
//! their own.

mod control_flow;
mod git;
mod sed;

pub(crate) use control_flow::expand_readonly_clauses;
pub(crate) use git::git_config_reads_only;
use git::git_reads_only;
use sed::sed_reads_only;

use super::effect::read_redirect_token;
use super::quotes_balanced;
use super::shell_word_spans;
use super::split_compound;
use super::strip_safe_redirects;
use crate::shell::decode_word;

/// Commands whose effect is reading or printing, provided their arguments
/// carry no writing form. A segment whose first command token is in this set,
/// whose arguments pass the rule below, and whose only shell constructs are
/// safe redirects (stripped) and command substitution (whose contents are
/// themselves read-only) is read-only, so a pipe chain of read-only commands
/// auto-allows.
///
/// Absent are passthrough builtins (command, env, exec, xargs) that run a
/// wrapped command, commands with dangerous positional forms (date sets the
/// clock, hostname sets the host, printenv leaks secrets), and anything whose
/// read form can write or run a program. They still ask, which is safe.
///
/// The set mixes commands that read files, commands that read the filesystem,
/// one repository client, and one network client. Every one of them is
/// admitted by the argument rule, never by the name alone: the name says what
/// the command usually does, the rule says what this call does.
const READONLY_COMMANDS: &[&str] = &[
    "[",
    "basename",
    "break",
    "cat",
    "continue",
    "curl",
    "cut",
    "df",
    "diff",
    "dirname",
    "du",
    "echo",
    "egrep",
    "false",
    "fgrep",
    "file",
    "find",
    "git",
    "grep",
    "groups",
    "head",
    "id",
    "jq",
    "ls",
    "md5",
    "pgrep",
    "printf",
    "ps",
    "pwd",
    "realpath",
    "rg",
    "sed",
    "seq",
    "sha256sum",
    "shasum",
    "sort",
    "ssh",
    "stat",
    "strings",
    "tail",
    "test",
    "tr",
    "true",
    "uname",
    "uniq",
    "wc",
    "whereis",
    "which",
    "whoami",
];

/// Predicates that delete a file, run a program, or write output into one.
const FIND_WRITE_PREDICATES: &[&str] = &[
    "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf", "-fls",
];

/// Long options of the network client that write a local file, upload one,
/// send a request body, or load configuration and command text.
const CURL_WRITE_LONG: &[&str] = &[
    "output",
    "remote",
    "upload-file",
    "config",
    "data",
    "form",
    "json",
    "url-query",
];

/// The short letters behind the long options above, plus the request method,
/// which a short option cluster can carry.
const CURL_WRITE_SHORT: &[char] = &['o', 'O', 'T', 'K', 'd', 'F', 'J', 'X'];

/// Whether a command with these arguments only reads. The argument rules are
/// why a name alone never decides: the same program that prints a count also
/// writes a file when one flag is added.
///
/// The network client is admitted only at the top level of a pipeline. Inside
/// a command substitution its request would run while the outer command is
/// still being judged, so the substitution stays a place where a network call
/// asks.
pub(super) fn command_reads_only(
    cmd: &str,
    args: &[&str],
    segment: &str,
    allow_network: bool,
) -> bool {
    if !READONLY_COMMANDS.contains(&cmd) {
        return false;
    }
    match cmd {
        "[" => args.last() == Some(&"]"),
        "break" | "continue" => {
            args.len() <= 1 && args.iter().all(|a| a.chars().all(|c| c.is_ascii_digit()))
        }
        "sort" | "uniq" | "printf" => !writes_output(cmd, segment),
        "find" => !args.iter().any(|arg| FIND_WRITE_PREDICATES.contains(arg)),
        "git" => git_reads_only(args),
        "rg" => !args.iter().any(|arg| arg.starts_with("--pre")),
        "sed" => sed_reads_only(args),
        "ssh" => ssh_prints_local_config(args),
        "curl" => allow_network && curl_reads_only(segment, args),
        _ => true,
    }
}

/// Whether an OpenSSH client invocation prints evaluated local configuration or
/// version text and exits without opening a network socket or running a proxy.
pub(crate) fn ssh_prints_local_config(args: &[&str]) -> bool {
    const VALUE_FLAGS: &[&str] = &[
        "-B", "-b", "-c", "-D", "-E", "-e", "-F", "-I", "-i", "-J", "-L", "-l", "-m", "-O", "-o",
        "-p", "-Q", "-R", "-S", "-W", "-w",
    ];
    let mut saw_local_flag = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        let lower = arg.to_ascii_lowercase();
        if lower.contains("proxycommand") || lower.contains("localcommand") {
            return false;
        }
        if arg == "--" {
            break;
        }
        if VALUE_FLAGS.contains(&arg) {
            let Some(val) = args.get(i + 1) else {
                return false;
            };
            let val_lower = val.to_ascii_lowercase();
            if val_lower.contains("proxycommand") || val_lower.contains("localcommand") {
                return false;
            }
            i += 2;
            continue;
        }
        if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.starts_with('-')
            && !cluster.is_empty()
        {
            for (pos, ch) in cluster.char_indices() {
                if matches!(ch, 'G' | 'V') {
                    saw_local_flag = true;
                }
                let flag_str = format!("-{ch}");
                if VALUE_FLAGS.contains(&flag_str.as_str()) {
                    if pos + ch.len_utf8() == cluster.len() {
                        i += 1;
                        if let Some(val) = args.get(i) {
                            let val_lower = val.to_ascii_lowercase();
                            if val_lower.contains("proxycommand")
                                || val_lower.contains("localcommand")
                            {
                                return false;
                            }
                        } else {
                            return false;
                        }
                    }
                    break;
                }
            }
        }
        i += 1;
    }
    saw_local_flag
}

/// Whether the network client would write, upload, or send a body. A request
/// reads only as a plain fetch whose every operand is an http or https URL and
/// whose text carries no expansion: a substitution inside the URL is what
/// turns a read into an upload of whatever the substitution printed.
fn curl_reads_only(segment: &str, args: &[&str]) -> bool {
    if segment.contains('$') || segment.contains('`') {
        return false;
    }
    let mut saw_url = false;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        i += 1;
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            // The named-target option carries its own operand; either spelling
            // still has to name an http address.
            if name == "url" {
                let target = match value {
                    Some(value) => value,
                    None => match args.get(i) {
                        Some(next) => {
                            i += 1;
                            next
                        }
                        None => return false,
                    },
                };
                if !is_http_url(target) {
                    return false;
                }
                saw_url = true;
                continue;
            }
            if name.is_empty() {
                continue;
            }
            if CURL_WRITE_LONG
                .iter()
                .any(|option| option.starts_with(name))
            {
                return false;
            }
            continue;
        }
        if let Some(cluster) = arg.strip_prefix('-') {
            if cluster.chars().any(|c| CURL_WRITE_SHORT.contains(&c)) {
                return false;
            }
            continue;
        }
        if !is_http_url(arg) {
            return false;
        }
        saw_url = true;
    }
    saw_url
}

fn is_http_url(arg: &str) -> bool {
    arg.starts_with("http://") || arg.starts_with("https://")
}

/// Whether a single-dash short option group carries the given flag letter.
pub(super) fn has_short_flag(arg: &str, letter: char) -> bool {
    arg.strip_prefix('-')
        .is_some_and(|cluster| !cluster.starts_with('-') && cluster.contains(letter))
}

/// Whether a read-only command was asked to write instead of print.
///
/// The redirect scan cannot see these forms: the destination is an argument,
/// not an operator. sort names its output file with a flag and can also point
/// its temporary files at a directory or hand them to a program, both of which
/// write. uniq names its output file with a second positional operand. cut and
/// tr print only, so they need no check.
fn writes_output(cmd: &str, segment: &str) -> bool {
    if !matches!(cmd, "sort" | "uniq" | "printf") {
        return false;
    }
    let raw_args: Vec<&str> = shell_word_spans(segment).into_iter().skip(1).collect();
    let args: Vec<String> = raw_args
        .iter()
        .map(|raw| raw.chars().filter(|&c| c != '"' && c != '\'').collect())
        .collect();
    if cmd == "printf" {
        return args.iter().any(|arg| arg == "-v" || arg.starts_with("-v"));
    }
    // Fail closed when an argument carries a backslash escape or shell
    // expansion: a static check cannot prove that the expanded token is not
    // an output flag or a second path argument.
    if raw_args
        .iter()
        .any(|raw| raw.contains('\\') || raw.contains('$') || raw.contains('`'))
    {
        return true;
    }
    match cmd {
        "sort" => args.iter().any(|arg| sort_writes(arg)),
        // uniq [OPTION]... [INPUT [OUTPUT]]: the second path argument is a file.
        "uniq" => args.iter().filter(|arg| is_path_arg(arg)).count() > 1,
        _ => false,
    }
}

/// Whether one argument of uniq names a path rather than an option. A single
/// dash stands for standard input, so it is a path argument too.
fn is_path_arg(arg: &str) -> bool {
    arg == "-" || !arg.starts_with('-')
}

/// Whether one argument of sort asks it to write. The long forms are matched
/// by prefix because the option set is unambiguous from the first letter, and
/// a short cluster is matched by the letter it carries.
fn sort_writes(arg: &str) -> bool {
    if let Some(long) = arg.strip_prefix("--") {
        let name = long.split('=').next().unwrap_or("");
        if name.is_empty() {
            return false;
        }
        return ["output", "temporary-directory", "compress-program"]
            .iter()
            .any(|option| option.starts_with(name));
    }
    match arg.strip_prefix('-') {
        Some(cluster) => cluster.contains('o') || cluster.contains('T'),
        None => false,
    }
}

/// How many nested command substitutions the check follows before it refuses.
/// The same number is the top level: a body reached at a lower count is
/// nested, and the rules that only hold at the top are dropped there.
const READONLY_DEPTH: u8 = 3;

/// Whether a compound command is entirely read-only: every segment passes the
/// read-only rule, no segment writes a file (safe redirects are stripped
/// first, and an argument-named destination is rejected), and every command
/// substitution nests read-only commands (depth-limited, fail-closed). A
/// leading move into one literal directory is transparent, because reading a
/// directory the user names is not a write. The destructive validator's word
/// scan catches destructive verbs anywhere in the content, and the egress
/// validator catches network tools at the top level, so a read-only shell
/// around a destructive substitution still asks via the inner scan.
pub fn is_readonly_compound(segments: &[&str]) -> bool {
    let Some(expanded) = expand_readonly_clauses(segments) else {
        return false;
    };
    let refs: Vec<&str> = expanded.iter().map(String::as_str).collect();
    is_readonly_compound_depth(&refs, READONLY_DEPTH)
}

fn is_readonly_compound_depth(segments: &[&str], depth: u8) -> bool {
    if segments.is_empty() || depth == 0 {
        return false;
    }
    // A leading move into one literal directory is transparent: it changes
    // where the following read commands look, and it has no effect of its own
    // beyond this shell. Only the first segment can be one, because its whole
    // purpose is to place the reads that come after it.
    let head = usize::from(segments.len() > 1 && is_literal_cd(segments[0]));
    segments[head..]
        .iter()
        .all(|s| is_readonly_segment(s, depth))
}

/// Whether a segment is exactly a move into one directory named literally.
/// An expansion or redirect would make the destination something the check
/// cannot see, so anything but two plain tokens is refused.
fn is_literal_cd(segment: &str) -> bool {
    let tokens: Vec<&str> = segment.split_whitespace().collect();
    match tokens.as_slice() {
        ["cd", dir] => !dir.contains(['$', '`', '>', '<']),
        _ => false,
    }
}

/// Extract safe input redirects, read-only process substitutions, and command
/// substitutions from a cleaned segment, returning the command line with
/// redirects removed and process substitutions replaced by a neutral file
/// descriptor operand alongside all nested substitution bodies.
pub(super) fn strip_readonly_constructs(stripped: &str) -> Option<(String, Vec<String>)> {
    let chars: Vec<char> = stripped.chars().collect();
    let n = chars.len();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut rewritten = String::with_capacity(stripped.len());
    let mut substs: Vec<String> = Vec::new();
    while i < n {
        let c = chars[i];
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                rewritten.push(c);
                i += 1;
                continue;
            }
            '"' if !in_single => {
                in_double = !in_double;
                rewritten.push(c);
                i += 1;
                continue;
            }
            _ => {}
        }
        if in_single {
            rewritten.push(c);
            i += 1;
            continue;
        }
        if in_double && c == '\\' {
            rewritten.push(c);
            if let Some(&next) = chars.get(i + 1) {
                rewritten.push(next);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // Arithmetic expansion $((...)) is integer math, not a command.
        if c == '$' && chars.get(i + 1) == Some(&'(') && chars.get(i + 2) == Some(&'(') {
            i = skip_arithmetic(&chars, i)?;
            rewritten.push('0');
            continue;
        }
        // Command substitution and backticks execute inside double quotes too.
        if c == '$' && i + 1 < n && chars[i + 1] == '(' {
            let end = find_matching_paren(&chars, i + 1)?;
            substs.push(chars[i + 2..end].iter().collect());
            if in_double {
                rewritten.push_str("subst");
            } else {
                rewritten.push_str("\"subst\"");
            }
            i = end + 1;
            continue;
        }
        if c == '`' {
            let rel = chars[i + 1..].iter().position(|&ch| ch == '`')?;
            let end = i + 1 + rel;
            substs.push(chars[i + 1..end].iter().collect());
            if in_double {
                rewritten.push_str("subst");
            } else {
                rewritten.push_str("\"subst\"");
            }
            i = end + 1;
            continue;
        }
        if in_double {
            rewritten.push(c);
            i += 1;
            continue;
        }
        if c == '<' && chars.get(i + 1) == Some(&'(') {
            let end = find_matching_paren(&chars, i + 1)?;
            substs.push(chars[i + 2..end].iter().collect());
            rewritten.push_str("/dev/fd/0");
            i = end + 1;
            continue;
        }
        if c == '<' && chars.get(i + 1) != Some(&'<') {
            // A plain input redirect reads a word into standard input. Rewrite
            // the operator to a space so the word is an ordinary operand,
            // judged by the read-only and sensitive-path rules like any
            // argument: a literal credential path still asks through
            // reads_credential_content, and a variable reads as it would as a
            // plain operand. A word that opens a network socket still asks: a
            // backslash could assemble the socket path past a substring match,
            // so a target carrying one is refused rather than decoded.
            let (target, _) = read_redirect_token(&chars, i + 1)?;
            if target.contains('\\') || target.contains("/dev/tcp") || target.contains("/dev/udp") {
                return None;
            }
            rewritten.push(' ');
            i += 1;
            continue;
        }
        // A here-string <<< feeds a word to standard input; it reads no file,
        // and any command substitution in the word is scanned as usual.
        if c == '<' && chars.get(i + 1) == Some(&'<') && chars.get(i + 2) == Some(&'<') {
            i += 3;
            continue;
        }
        if c == '>' || c == '<' {
            return None;
        }
        rewritten.push(c);
        i += 1;
    }
    Some((rewritten, substs))
}

pub(super) fn substitutions_read_only(bodies: &[String]) -> bool {
    substitutions_read_only_depth(bodies, READONLY_DEPTH - 1)
}

fn substitutions_read_only_depth(bodies: &[String], depth: u8) -> bool {
    for body in bodies {
        let segs = split_compound(body);
        let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
        let Some(expanded) = expand_readonly_clauses(&refs) else {
            return false;
        };
        let exp_refs: Vec<&str> = expanded.iter().map(String::as_str).collect();
        if !is_readonly_compound_depth(&exp_refs, depth) {
            return false;
        }
    }
    true
}

fn is_readonly_segment(seg: &str, depth: u8) -> bool {
    if depth == 0 || !quotes_balanced(seg) {
        return false;
    }
    let stripped = strip_safe_redirects(seg);
    let Some((rewritten, bodies)) = strip_readonly_constructs(&stripped) else {
        return false;
    };
    let tokens: Vec<&str> = shell_word_spans(&rewritten);
    let Some(first) = tokens.first() else {
        return false;
    };
    if first.contains('=') {
        return false;
    }
    let cmd = decode_word(first);
    let args: Vec<String> = tokens[1..].iter().map(|t| decode_word(t)).collect();
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    // A live parameter expansion used as the script is opaque: the shell may
    // expand it to a write command the walk never sees, and after expansion
    // the text can inject a command separator inside a substitution. Command
    // and arithmetic substitutions are already extracted above, so a dollar
    // outside single quotes is a variable reference and fails closed. A
    // single-quoted dollar is a literal, which is how a script spells its
    // last-line address.
    if cmd == "sed" && tokens.iter().any(|t| has_live_expansion(t)) {
        return false;
    }
    if !command_reads_only(&cmd, &arg_refs, &rewritten, depth >= READONLY_DEPTH) {
        return false;
    }
    substitutions_read_only_depth(&bodies, depth - 1)
}

/// Whether a raw word carries an expansion the shell would perform: a dollar
/// or a backtick outside single quotes, not escaped by a backslash. The scan
/// follows the shell's own quoting, so an escaped quote is a literal and
/// toggles nothing, and an escaped dollar is a literal the shell does not
/// expand. A quote only opens its own mode: a double quote inside single
/// quotes, or a single quote inside double quotes, is ordinary text, and
/// inside double quotes the shell still expands a dollar. So a lone
/// apostrophe or an escaped quote cannot hide the dollar that follows it.
/// Inside single quotes a dollar is a literal, which is how a script spells
/// its last-line address.
fn has_live_expansion(raw: &str) -> bool {
    let mut chars = raw.chars();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                chars.next();
            }
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '$' | '`' if !in_single => return true,
            _ => {}
        }
    }
    false
}

/// Skip the arithmetic expansion $((...)) whose dollar sits at open and return
/// the index past it, or None when it is unbalanced or nests a command
/// substitution. Pure arithmetic and plain variable references are safe; a
/// substitution inside arithmetic is rare and the arithmetic operators (>, <,
/// &&, ||) would read as shell syntax if parsed as a command, so such a form
/// fails closed and asks.
fn skip_arithmetic(chars: &[char], open: usize) -> Option<usize> {
    let end = find_matching_paren(chars, open + 1)?;
    let inner_start = open + 3;
    let inner_end = end.saturating_sub(1);
    if inner_end >= inner_start {
        let inner: String = chars[inner_start..inner_end].iter().collect();
        if inner.contains("$(") || inner.contains('`') {
            return None;
        }
    }
    Some(end + 1)
}

/// Find the index of the close paren matching the open paren at the given
/// position, quote-aware so a paren inside quotes is not counted. Returns
/// None when unbalanced (the caller fails closed).
pub(super) fn find_matching_paren(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = open;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            _ => {
                if !in_single && !in_double {
                    if c == '(' {
                        depth += 1;
                    } else if c == ')' {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Whether an ssh command carried in a git ssh env variable only sets
/// keepalive-style options. The program is ssh (bare or through a path), and
/// every option that takes a value is a plain connection-tuning option, none of
/// which forwards a port, tunnels a proxy, or runs a remote command. Anything
/// else, such as a ProxyCommand, a -L/-R forward, a -o that runs a helper, or a
/// trailing host and command, is not a plain keepalive and lets the value stay
/// unread.
pub(crate) fn is_safe_ssh_keepalive(value: &str) -> bool {
    // A shell expansion, a command substitution, or any separator in the value
    // runs or splits something the scan never read, so any such character
    // refuses the whole value outright. This runs before the token walk so a
    // value like ssh -o ServerAliveInterval=$(curl ...) cannot slip through.
    if value.contains(['$', '`', '(', ')', '\\', ';', '|', '&', '<', '>']) {
        return false;
    }
    let tokens: Vec<&str> = value
        .trim_matches(|c| c == '\'' || c == '"')
        .split_whitespace()
        .collect();
    let Some((program, rest)) = tokens.split_first() else {
        return false;
    };
    if program.rsplit('/').next().unwrap_or(program) != "ssh" {
        return false;
    }
    let mut index = 0;
    while index < rest.len() {
        let token = rest[index];
        // The only allowed flags are the address-family selectors, which reach
        // no external program. Everything else must be an -o name=value option
        // from the keepalive allowlist, in either the spaced or the glued
        // spelling.
        if token == "-4" || token == "-6" {
            index += 1;
            continue;
        }
        let option = if token == "-o" {
            match rest.get(index + 1) {
                Some(next) => {
                    index += 2;
                    *next
                }
                None => return false,
            }
        } else if let Some(glued) = token.strip_prefix("-o") {
            index += 1;
            glued
        } else {
            // Any other flag, or a bare word (a host or a remote command), is
            // not a plain keepalive, so the value stays unread.
            return false;
        };
        if !is_keepalive_setting(option) {
            return false;
        }
    }
    true
}

/// Whether one -o option is a plain connection-tuning keepalive. The key must be
/// on a short allowlist and the value must be a bare number or yes/no, so an
/// option that runs an external program, redirects a host, or loads a provider
/// never passes.
fn is_keepalive_setting(option: &str) -> bool {
    let option = option.trim_matches(|c| c == '\'' || c == '"');
    let Some((key, value)) = option.split_once('=') else {
        return false;
    };
    let value = value.to_ascii_lowercase();
    let numeric = !value.is_empty() && value.chars().all(|c| c.is_ascii_digit());
    let boolean = matches!(value.as_str(), "yes" | "no");
    match key.to_ascii_lowercase().as_str() {
        "serveraliveinterval" | "serveralivecountmax" | "connecttimeout" => numeric,
        "tcpkeepalive" | "batchmode" => boolean,
        _ => false,
    }
}
