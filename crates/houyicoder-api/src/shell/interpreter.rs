//! Reading the code an interpreter is handed.
//!
//! A program that only reads is the one interpreter use the approval can
//! vouch for: it consumes a response or a local file and prints part of it.
//! The test is positive on purpose. A module, an attribute, or a call this
//! file has not named is refused, so a spelling the author did not think of
//! fails closed. The same rule decides which interpreter code a command walk
//! may set aside, because that code carries the separators the walk splits on.

use super::heredoc::heredoc_starts;

mod powershell;
mod python;

pub use powershell::read_only as powershell_read_only;

/// One effect interpreter code can have on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeEffect {
    /// The code reads files, the only effect a verified reader may have.
    ReadsFiles,
    /// The code creates, writes, or removes files.
    WritesFiles,
    /// The code starts another program.
    SpawnsProcess,
    /// The code reaches the network.
    Network,
    /// The code sends a signal to another process.
    SendsSignal,
    /// The code asks for elevated privileges.
    EscalatesPrivilege,
    /// The code names a credential or control path.
    AccessesProtectedPath,
    /// The code carries an operation this scan cannot verify.
    Unknown,
}

/// One recorded effect with the concrete evidence that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeEvidence {
    /// The effect this evidence supports.
    pub effect: CodeEffect,
    /// A short description of the construct that produced the effect.
    pub detail: String,
}

/// The effects one interpreter body can have, derived once from its syntax.
///
/// The validators read these facts rather than tokenizing the source text
/// again, so a string literal can never be mistaken for a call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeFacts {
    effects: Vec<CodeEffect>,
    evidence: Vec<CodeEvidence>,
}

impl CodeFacts {
    /// The effects in the order they were first recorded.
    pub fn effects(&self) -> &[CodeEffect] {
        &self.effects
    }

    /// The evidence for each recorded effect.
    pub fn evidence(&self) -> &[CodeEvidence] {
        &self.evidence
    }

    /// Whether the effect was recorded.
    pub fn has(&self, effect: CodeEffect) -> bool {
        self.effects.contains(&effect)
    }

    /// Whether the code only reads or has no effect at all.
    pub fn is_read_only(&self) -> bool {
        self.effects
            .iter()
            .all(|effect| *effect == CodeEffect::ReadsFiles)
    }

    /// Whether the code can act beyond what a kernel write fence bounds.
    ///
    /// Privilege escalation and a protected path always reach past it. A
    /// network call or an operation this scan cannot verify reaches past it
    /// only while the network axis is open; with that axis confined the
    /// kernel bounds the same escape.
    pub fn reaches_past_write_fence(&self, network_confined: bool) -> bool {
        self.has(CodeEffect::EscalatesPrivilege)
            || self.has(CodeEffect::AccessesProtectedPath)
            || (!network_confined
                && (self.has(CodeEffect::Network) || self.has(CodeEffect::Unknown)))
    }

    /// Record an effect and the evidence that produced it.
    pub fn record(&mut self, effect: CodeEffect, detail: &str) {
        if !self.effects.contains(&effect) {
            self.effects.push(effect);
        }
        let evidence = CodeEvidence {
            effect,
            detail: detail.to_string(),
        };
        if !self.evidence.contains(&evidence) {
            self.evidence.push(evidence);
        }
    }

    /// Fold another body's facts into this one.
    pub fn merge(&mut self, other: CodeFacts) {
        for item in other.evidence {
            self.record(item.effect, &item.detail);
        }
    }
}

/// Programs in an opaque body that escalate privileges or overwrite raw
/// devices, so the effect always reaches past a kernel write fence.
const PRIVILEGED_WORDS: &[&str] = &["sudo", "doas", "pkexec", "dd", "truncate"];

/// Network clients and dynamic loaders an opaque body can name to reach
/// outside the machine while the network axis is open.
const EGRESS_WORDS: &[&str] = &[
    "__import__",
    "aiohttp",
    "ctypes",
    "curl",
    "dgram",
    "eval",
    "fetch",
    "ftplib",
    "http",
    "httplib",
    "httpx",
    "netcat",
    "paramiko",
    "requests",
    "rsync",
    "scp",
    "sftp",
    "smtplib",
    "socket",
    "ssh",
    "telnet",
    "telnetlib",
    "urllib",
    "urllib2",
    "urllib3",
    "websocket",
    "websockets",
    "wget",
    "xmlrpc",
];

/// Programs in a shell command that send a signal to another process.
const SIGNAL_WORDS: &[&str] = &["kill", "pkill", "killall"];

/// Commands that run the command named after their own arguments.
const TRANSPARENT_PREFIXES: &[&str] = &[
    "builtin", "command", "doas", "env", "nohup", "pkexec", "sudo", "time", "xargs",
];

/// Record the effects a body without a deterministic analyzer names. A body
/// this scan cannot parse is still read conservatively for privilege, raw
/// write, network, and signal words; prose comments are skipped so discussion
/// does not read as a call.
pub(super) fn record_shell_words(facts: &mut CodeFacts, text: &str) {
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        for word in split_words(trimmed) {
            if PRIVILEGED_WORDS.contains(&word.as_str()) {
                facts.record(
                    CodeEffect::EscalatesPrivilege,
                    "names a privilege or raw-write program",
                );
            } else if EGRESS_WORDS.contains(&word.as_str()) {
                facts.record(
                    CodeEffect::Network,
                    "names a network client or dynamic loader",
                );
            }
        }
        for segment in trimmed.split([';', '|', '&', '(', ')', '`']) {
            let words = split_words(segment);
            if command_sends_signal(&words) {
                facts.record(CodeEffect::SendsSignal, "names a signal-sending command");
            }
        }
    }
}

fn split_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn command_sends_signal(words: &[String]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    if first == "find" {
        return words.windows(2).any(|pair| {
            matches!(pair[0].as_str(), "-exec" | "-execdir" | "-ok")
                && SIGNAL_WORDS.contains(&pair[1].as_str())
        });
    }
    if SIGNAL_WORDS.contains(&first.as_str()) {
        return true;
    }
    TRANSPARENT_PREFIXES.contains(&first.as_str())
        && words
            .iter()
            .skip(1)
            .any(|word| SIGNAL_WORDS.contains(&word.as_str()))
}

/// Derive the typed effects of one interpreter program body.
///
/// Python and PowerShell have deterministic analyzers. Any other language is
/// code this scan cannot parse: a non-empty body is reported as writing files
/// and a conservative word scan records the privilege, raw-write, network,
/// and signal names it carries.
pub fn analyze_interpreter_code(program: &str, code: &str) -> CodeFacts {
    let file = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let name = file
        .strip_suffix(".exe")
        .unwrap_or(file)
        .to_ascii_lowercase();
    if is_interpreter_name(&name) {
        return python::analyze(code);
    }
    if name == "powershell" || name == "pwsh" {
        return powershell::analyze(code);
    }
    let mut facts = CodeFacts::default();
    if !code.trim().is_empty() {
        facts.record(
            CodeEffect::WritesFiles,
            "opaque language body cannot be verified as read-only",
        );
    }
    record_shell_words(&mut facts, code);
    facts
}

/// Whether interpreter code only reads what it is given.
///
/// Every import names a permitted module, no refused attribute appears, and
/// each call that reaches outside the process either inspects a name or opens
/// a file for reading. Code with no import at all passes the import half,
/// which is what a short one-liner looks like.
pub fn is_read_only_program(code: &str) -> bool {
    python::analyze(code).is_read_only()
}

/// The command with every verified read-only interpreter body replaced by a
/// no-op, or None when one body is not read-only.
///
/// A body is removed rather than skipped because it contains the separators a
/// caller splits the command on: a JSON one-liner carries semicolons and
/// parentheses, and leaving them in would cut the script into segments the
/// caller reads as commands. A body arrives as an inline -c or -e argument, or
/// through a quoted heredoc on standard input. An unquoted heredoc refuses the
/// whole command, because the shell expands that body before the program reads
/// it, so the text the program runs is not the text this rule judged.
pub fn without_read_only_code(command: &str) -> Option<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut index = 0;
    while index < chars.len() {
        if !chars[index].is_ascii_alphabetic() {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && (chars[index].is_ascii_alphanumeric() || chars[index] == '_') {
            index += 1;
        }
        let word: String = chars[start..index].iter().collect();
        if !is_interpreter_name(&word) {
            out.push_str(&word);
            continue;
        }
        if let Some((body, after)) = inline_body(&chars, index) {
            if !is_read_only_program(&body) {
                return None;
            }
            out.push_str(" true ");
            index = after;
            continue;
        }
        match heredoc_code(&chars, index) {
            HeredocCode::Absent => out.push_str(&word),
            HeredocCode::Unverified => return None,
            HeredocCode::Verified { body, after } => {
                if !is_read_only_program(&body) {
                    return None;
                }
                out.push_str(" true ");
                index = after;
            }
        }
    }
    Some(out)
}

/// Whether a word names an interpreter whose code this rule can read. Only
/// Python: the check reads import statements, and an interpreter without them
/// has no form to read.
pub fn is_interpreter_name(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "python" | "python2" | "python3"
    )
}

/// The code an interpreter receives through a heredoc after this word.
enum HeredocCode {
    /// No heredoc operator follows the word.
    Absent,
    /// A heredoc operator follows the word, and this rule cannot vouch for the
    /// body: several operators on the line, an unquoted delimiter, or a body
    /// whose closing delimiter never appears.
    Unverified,
    /// A quoted heredoc body and the index just past its closing delimiter
    /// line.
    Verified { body: String, after: usize },
}

/// Read the heredoc an interpreter word is handed on standard input. The body
/// starts on the line after the operator and ends at the delimiter line.
fn heredoc_code(chars: &[char], from: usize) -> HeredocCode {
    let line_end = chars[from..]
        .iter()
        .position(|&c| c == '\n')
        .map_or(chars.len(), |at| from + at);
    let operator_line: String = chars[from..line_end].iter().collect();
    let starts = heredoc_starts(&operator_line);
    let [start] = starts.as_slice() else {
        return if starts.is_empty() {
            HeredocCode::Absent
        } else {
            HeredocCode::Unverified
        };
    };
    if !start.quoted {
        return HeredocCode::Unverified;
    }
    let mut body = String::new();
    let mut at = line_end + 1;
    while at < chars.len() {
        let end = chars[at..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(chars.len(), |offset| at + offset);
        let line: String = chars[at..end].iter().collect();
        let line = line.strip_suffix('\r').unwrap_or(&line);
        let compared = if start.tab_strip {
            line.trim_start_matches('\t')
        } else {
            line
        };
        if compared == start.delim {
            let after = if end < chars.len() { end + 1 } else { end };
            return HeredocCode::Verified { body, after };
        }
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(line);
        at = end + 1;
    }
    HeredocCode::Unverified
}

/// The quoted body after a -c or -e flag, and the index just past its quote.
fn inline_body(chars: &[char], from: usize) -> Option<(String, usize)> {
    let mut index = from;
    while chars.get(index) == Some(&' ') {
        index += 1;
    }
    if chars.get(index) != Some(&'-') {
        return None;
    }
    if !matches!(
        chars.get(index + 1).map(|c| c.to_ascii_lowercase()),
        Some('c' | 'e')
    ) {
        return None;
    }
    index += 2;
    while chars.get(index) == Some(&' ') {
        index += 1;
    }
    let quote = *chars.get(index)?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let body_start = index + 1;
    let mut end = body_start;
    while end < chars.len() {
        if quote == '"' && chars[end] == '\\' && end + 1 < chars.len() {
            end += 2;
            continue;
        }
        if chars[end] == quote {
            break;
        }
        end += 1;
    }
    let body: String = chars[body_start..end].iter().collect();
    Some((body, end + 1))
}

#[cfg(test)]
mod tests;
