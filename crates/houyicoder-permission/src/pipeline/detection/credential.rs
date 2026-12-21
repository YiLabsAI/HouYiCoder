//! Detecting a command that reads a system secret store.
//!
//! The credential path check covers files on disk (a key file, a cloud
//! credential file). It does not cover the operating system keychain, a
//! secret service, or the environment, where a secret is read by running a
//! tool or by listing variables rather than by naming a path. This module reads
//! the command position and the environment-variable names so a secret read
//! through those routes escalates like a credential file read does.

use super::is_shell_tool;
use crate::decision::{AskReason, AskSource, Decision, RiskTier};
use crate::mode::ToolRequest;
#[cfg(test)]
use crate::pipeline::Immunity;
use crate::pipeline::{GateCtx, Stage, Validator};
use crate::shell::{ShellCommand, canonical_scan, program_name};

/// The tools that read the system keychain or secret service.
const SECRET_STORE_TOOLS: &[&str] = &["security", "secret-tool"];
/// The programs that print the environment. Both are external printers that
/// only read. The shell builtins that can also print, such as set and export,
/// are left out because their argument-less form is indistinguishable from an
/// assignment, so a set of a secret-named variable would read as a dump.
const ENV_PRINTERS: &[&str] = &["env", "printenv"];
/// The name fragments that mark an environment variable as a secret. A printer
/// that lists or filters for one of these names reaches a credential.
const SECRET_NAME_FRAGMENTS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "api-key",
    "access_key",
    "access-key",
    "private_key",
    "private-key",
    "credential",
    "bearer",
];

/// Whether a name (an environment variable, or the argument text of a printer
/// and its filter) names a credential. Most fragments match anywhere in the
/// name. A bare auth is matched as a whole word split on the separators a shell
/// word and an environment filter carry (underscore, hyphen, space, equals, a
/// variable sigil, a quote), so $auth or grep -i "auth" marks a secret while
/// $author does not, which a plain substring would wrongly flag.
fn name_marks_secret(name: &str) -> bool {
    if SECRET_NAME_FRAGMENTS.iter().any(|frag| name.contains(frag)) {
        return true;
    }
    name.split(['_', '-', ' ', '\t', '=', '$', '{', '}', '"', '\'', '|'])
        .any(|word| word == "auth" || word == "oauth")
}

/// Whether a command reads a system secret store or lists secret-named
/// environment variables.
pub(super) fn reads_secret_store(tool_name: &str, content: &str) -> bool {
    if !is_shell_tool(tool_name) || content.is_empty() {
        return false;
    }
    let scan = canonical_scan(content);
    if scan.commands().iter().any(command_reads_secret) {
        return true;
    }
    // A bare environment dump filtered for a secret name reaches a secret even
    // though the printer itself names nothing: env | grep -i token prints the
    // matching variables. The printer and the filter are separate stages, so
    // the pair is read across the command list.
    let dumps_environment = scan.commands().iter().any(command_dumps_environment);
    dumps_environment && text_names_secret(content)
}

/// Whether the text mentions a fragment that marks a secret name, so a filter
/// over an environment dump would select a secret. The auth word is matched the
/// same whole-word way the variable check uses, so a filter for "auth selection"
/// prose is not read as a secret while a filter for auth is.
fn text_names_secret(content: &str) -> bool {
    name_marks_secret(&content.to_ascii_lowercase())
}

/// Whether one invocation prints the whole environment with no argument that
/// restricts it, the form whose output a later filter can select from. The
/// printer names set too, whose bare form prints every variable including the
/// exported secrets a filter would select. export is left out: the scanner
/// strips a leading assignment, so its argument-less form is identical whether
/// it prints the environment or sets one variable, and a set of a secret-named
/// variable must not read as a dump.
fn command_dumps_environment(command: &ShellCommand) -> bool {
    let program = program_name(command.program()).to_ascii_lowercase();
    matches!(program.as_str(), "env" | "printenv" | "set") && command.args().is_empty()
}

/// Whether one invocation reads a secret store or dumps secret-named env vars.
fn command_reads_secret(command: &ShellCommand) -> bool {
    let program = program_name(command.program()).to_ascii_lowercase();
    if SECRET_STORE_TOOLS.contains(&program.as_str()) {
        return secret_store_call_reads(command, &program);
    }
    if ENV_PRINTERS.contains(&program.as_str()) && env_dump_names_secret(command) {
        return true;
    }
    // A printer that echoes a secret-named variable hands the value to the
    // terminal and any log beside it: echo $API_KEY, printf '%s' $TOKEN. The
    // expansion is read by name because its value is not text the scan sees.
    PRINTER_PROGRAMS.contains(&program.as_str()) && echoes_secret_variable(command)
}

/// The programs that print their arguments to the terminal, where an expanded
/// secret lands in scrollback and any captured log.
const PRINTER_PROGRAMS: &[&str] = &["echo", "printf"];

/// Whether a printer's arguments expand a secret-named variable. A bare $NAME
/// or ${NAME...} whose name carries a secret fragment counts; the literal text
/// of the rest of the command is ignored so a commit message naming a secret
/// is not read as printing one.
fn echoes_secret_variable(command: &ShellCommand) -> bool {
    command.args().iter().any(|arg| {
        let lower = arg.to_ascii_lowercase();
        let mut rest = lower.as_str();
        while let Some(at) = rest.find('$') {
            let after = &rest[at + 1..];
            let name: String = after
                .trim_start_matches('{')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if name_marks_secret(&name) {
                return true;
            }
            rest = after;
        }
        false
    })
}

/// Whether a secret-store tool invocation reads a stored secret rather than
/// inspecting its own help or listing keychain metadata without the secret. A
/// bare security call with a help flag, and a secret-tool subcommand that does
/// not look up a value, are not reads of a secret.
fn secret_store_call_reads(command: &ShellCommand, program: &str) -> bool {
    let args: Vec<String> = command
        .args()
        .iter()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if args
        .iter()
        .any(|a| a == "-h" || a == "--help" || a == "help")
    {
        return false;
    }
    match program {
        "security" => security_reads_secret(&args),
        "secret-tool" => args.first().is_some_and(|a| a == "lookup" || a == "search"),
        _ => false,
    }
}

/// Whether a security call fetches a stored secret. The find-password verbs
/// read a stored password or key, export dumps identities and private keys, and
/// a keychain dump enumerates every stored credential, so all ask. The
/// certificate and identity finders print public metadata, and list-keychains
/// and show-keychain-info only name the keychain, so they are not secret reads.
fn security_reads_secret(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "find-generic-password"
                | "find-internet-password"
                | "find-key"
                | "dump-keychain"
                | "export"
        )
    })
}

/// Whether an environment printer reaches a secret-named variable, either by
/// naming one or by a filter that would select one. An argument carrying an
/// assignment is skipped, since export NAME=value sets a variable rather than
/// reading one.
fn env_dump_names_secret(command: &ShellCommand) -> bool {
    let mut text = command.program().to_ascii_lowercase();
    for arg in command.args() {
        let lower = arg.to_ascii_lowercase();
        if lower.contains('=') {
            continue;
        }
        text.push(' ');
        text.push_str(&lower);
    }
    name_marks_secret(&text)
}

/// Reading a system secret store or listing secret-named environment
/// variables asks for a human confirm. The file credential check covers a key
/// file on disk; this covers the keychain, a secret service, and the
/// environment, where a secret is read by running a tool rather than by naming
/// a path. Always a hard confirm: reading a secret decides which account a
/// later call acts as.
pub struct CredentialAccessValidator;

impl Validator for CredentialAccessValidator {
    fn name(&self) -> &'static str {
        "credential_access"
    }
    fn stage(&self) -> Stage {
        Stage::Detection
    }
    #[cfg(test)]
    fn immunity(&self) -> Immunity {
        Immunity::ModeImmune
    }
    #[cfg(test)]
    fn consent_overridable(&self) -> bool {
        false
    }
    fn check(&self, req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> Option<Decision> {
        if !reads_secret_store(req.tool_name, ctx.content) {
            return None;
        }
        Some(Decision::Ask(AskReason {
            source: AskSource::SystemSafety,
            validator: self.name(),
            detail: "reading a system secret store or secret-named environment variables needs confirmation".into(),
            tier: Some(RiskTier::Confirm),
            containment_note: None,
        }))
    }
}
