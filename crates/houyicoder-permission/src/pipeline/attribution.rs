//! Action attribution for detection-stage ask cards. Maps raw shell command
//! constructs to the concrete action taken — publishing, overwriting history,
//! deleting files — so the user decides about the risk they are approving
//! rather than an abstract category that hides it. The sentence derives from
//! the same scan the validators use, so the card and the decision stay in one
//! vocabulary.

use houyicoder_api::shell::interpreter::{CodeEffect, CodeEvidence};

use crate::compound::{is_attestable, is_effect_safe, starts_with_supported_command};
use crate::decision::RiskTier;
use crate::pipeline::detection::{PRIVILEGE_LAUNCHERS, RAW_WRITE_PROGRAMS, request_sends_data};
use crate::shell::{ShellCommand, ShellScan, canonical_scan};

/// One assessment of a destructive call: the prompt tier and, when a typed
/// code effect is what forces confirmation, the evidence that decided it. The
/// tier and the card sentence both read this value, so the reason a call asks
/// for confirmation is the reason the card names.
pub(super) struct RiskAssessment {
    pub(super) tier: RiskTier,
    pub(super) deciding_evidence: Option<CodeEvidence>,
}

/// Assess a destructive call from one scan. Without a write fence every local
/// write can leave the workspace, so the call confirms. With the fence on,
/// confirmation comes from a privilege launcher, a raw write, unreadable code,
/// or a typed effect that reaches past the fence; a single code effect that
/// tips the tier is kept as the deciding evidence when no command condition
/// already forced confirmation. Dynamic code the scan cannot follow records
/// no reaching effect of its own, so it keeps the countdown tier; only code
/// whose source cannot be read at all holds at confirm.
pub(super) fn assess_destructive(
    scan: &ShellScan,
    writes_confined: bool,
    network_confined: bool,
) -> RiskAssessment {
    if !writes_confined {
        return RiskAssessment {
            tier: RiskTier::Confirm,
            deciding_evidence: None,
        };
    }
    if scan.unreadable_code() {
        return RiskAssessment {
            tier: RiskTier::Confirm,
            deciding_evidence: matching_evidence(scan, CodeEffect::Unknown),
        };
    }
    let command_confirm = scan.commands().iter().any(|command| {
        command.escalated().is_some()
            || command.is_one_of(PRIVILEGE_LAUNCHERS)
            || command.is_one_of(RAW_WRITE_PROGRAMS)
    });
    let effect = deciding_effect(scan, network_confined);
    let tier = if command_confirm || effect.is_some() {
        RiskTier::Confirm
    } else {
        RiskTier::Countdown
    };
    let deciding_evidence = if command_confirm {
        None
    } else {
        effect.and_then(|effect| matching_evidence(scan, effect))
    };
    RiskAssessment {
        tier,
        deciding_evidence,
    }
}

/// The code effect that reaches past the write fence, in the order the fence
/// rule names them. Privilege and protected paths always reach; network
/// reaches while the network axis is open. Unknown dynamic code stays under
/// the fence and keeps the countdown tier.
fn deciding_effect(scan: &ShellScan, network_confined: bool) -> Option<CodeEffect> {
    let facts = scan.code_facts();
    for effect in [
        CodeEffect::EscalatesPrivilege,
        CodeEffect::AccessesProtectedPath,
    ] {
        if facts.has(effect) {
            return Some(effect);
        }
    }
    if !network_confined && facts.has(CodeEffect::Network) {
        return Some(CodeEffect::Network);
    }
    None
}

fn matching_evidence(scan: &ShellScan, effect: CodeEffect) -> Option<CodeEvidence> {
    scan.code_facts()
        .evidence()
        .iter()
        .find(|evidence| evidence.effect == effect)
        .cloned()
}

/// The sentence for one typed code effect.
fn effect_sentence(effect: CodeEffect) -> &'static str {
    match effect {
        CodeEffect::EscalatesPrivilege => "script requests elevated privileges",
        CodeEffect::AccessesProtectedPath => "script accesses a protected or credential path",
        CodeEffect::Network => "script makes network requests",
        CodeEffect::SendsSignal => "script sends signals to processes",
        CodeEffect::SpawnsProcess => "script runs external commands",
        CodeEffect::WritesFiles => "script writes or modifies files",
        CodeEffect::Unknown => {
            "script contains dynamic operations that cannot be verified statically"
        }
        CodeEffect::ReadsFiles => "script reads files",
    }
}

/// The risk sentence for a destructive ask under an explicit network
/// containment state, used by tests that drive the card text directly.
#[cfg(test)]
pub(super) fn describe_destructive(content: &str, network_confined: bool) -> String {
    let scan = canonical_scan(content);
    let assessment = assess_destructive(&scan, true, network_confined);
    describe_destructive_scan(&scan, &assessment)
}

/// The risk sentence for an assessment already computed from the same scan.
pub(super) fn describe_destructive_scan(scan: &ShellScan, assessment: &RiskAssessment) -> String {
    if scan.has_unresolved_program() {
        return "executable path uses a runtime variable and cannot be verified statically".into();
    }
    if let Some(evidence) = &assessment.deciding_evidence {
        return effect_sentence(evidence.effect).into();
    }
    for command in scan.commands() {
        let predicate = deletion_predicate(command.program());
        let Some(launcher) = command.escalated() else {
            match (command.program(), predicate) {
                ("su" | "sudo", _) => {
                    return format!(
                        "{} runs a command with elevated privileges",
                        command.program()
                    );
                }
                (program, Some(predicate)) => return format!("{program} {predicate}"),
                _ => continue,
            }
        };
        let Some(predicate) = predicate else {
            return format!("{launcher} runs a command with elevated privileges");
        };
        return format!("{launcher} runs {}, which {predicate}", command.program());
    }
    // No deciding effect: the card names the strongest effect the code carries.
    let facts = scan.code_facts();
    for effect in [
        CodeEffect::EscalatesPrivilege,
        CodeEffect::AccessesProtectedPath,
        CodeEffect::Network,
        CodeEffect::SendsSignal,
        CodeEffect::SpawnsProcess,
        CodeEffect::WritesFiles,
        CodeEffect::Unknown,
    ] {
        if facts.has(effect) {
            return effect_sentence(effect).into();
        }
    }
    if scan.opaque_code() {
        return effect_sentence(CodeEffect::Unknown).into();
    }
    "destructive pattern needs confirmation".into()
}

/// What the program does to files, as the predicate a sentence completes with.
fn deletion_predicate(program: &str) -> Option<&'static str> {
    match program {
        "rm" | "rmdir" | "unlink" => Some("deletes files or directories"),
        "dd" => Some("writes raw bytes to a device or file"),
        "truncate" => Some("shrinks or empties a file"),
        _ => None,
    }
}

/// The first step of a compound the gate cannot verify, named so the user
/// reads which step to decide about. The step text is trimmed to the head
/// of the segment, keeping the card to one line.
pub(super) fn compound_unverified_step(segments: &[&str]) -> String {
    // Prefer a segment that is neither attestable nor effect-safe under a
    // fence, or whose leading command is outside the supported effect set, so
    // a safe temporary redirect is not blamed ahead of an opaque interpreter
    // or binary execution.
    for segment in segments {
        if (!is_attestable(segment) && !is_effect_safe(segment, true))
            || !starts_with_supported_command(segment)
        {
            return clip_step_head(segment);
        }
    }
    for segment in segments {
        if !is_attestable(segment) {
            return clip_step_head(segment);
        }
    }
    segments
        .first()
        .map(|s| clip_step_head(s))
        .unwrap_or_default()
}

fn clip_step_head(segment: &str) -> String {
    let head: String = segment.chars().take(40).collect();
    let mut head = head.trim().to_string();
    if head.chars().count() == 40 {
        head.push('…');
    }
    head
}

pub(super) fn describe_egress_reason(content: &str, outputs_safe: bool) -> String {
    let scan = canonical_scan(content);
    for command in scan.commands() {
        if let Some(reason) = git_reason(command) {
            return reason;
        }
        let program = command.program();
        match program {
            "cargo" | "npm" if names_word(command, 1, "publish") => {
                return format!("{program} publish publishes a package to an external registry");
            }
            "pip" if names_word(command, 1, "upload") => {
                return "pip upload publishes a package to an external registry".into();
            }
            "ssh" | "scp" | "sftp" | "rsync" => {
                return format!("{program} opens a remote host connection or file transfer");
            }
            "curl" | "wget" if request_sends_data(command) => {
                return format!("{program} sends data to a remote endpoint");
            }
            _ => {}
        }
    }
    if !outputs_safe {
        return "this command writes a local file; origin approval does not authorize file output"
            .into();
    }
    "this command reaches the network".into()
}

/// The sentence for a git call that reaches a remote.
fn git_reason(command: &ShellCommand) -> Option<String> {
    let (sub, args) = command.git_subcommand()?;
    match sub.to_ascii_lowercase().as_str() {
        "push" => {
            if args
                .iter()
                .any(|word| matches!(word.as_str(), "-f" | "--force" | "--force-with-lease"))
            {
                return Some("git push --force overwrites history on a remote repository".into());
            }
            Some("git push publishes local commits to a remote repository".into())
        }
        "pull" | "clone" => Some(format!(
            "git {sub} fetches from a remote and modifies the local working tree"
        )),
        _ => None,
    }
}

/// Whether the word at an index is the named word, compared without case.
fn names_word(command: &ShellCommand, index: usize, name: &str) -> bool {
    command
        .word(index)
        .is_some_and(|word| word.eq_ignore_ascii_case(name))
}
