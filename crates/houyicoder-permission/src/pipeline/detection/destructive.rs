//! The destructive-command validator and the checks that decide whether a
//! destructive invocation asks. A destructive program (rm, sudo, dd, truncate,
//! unlink) or a privilege launcher in command position escalates to an ask, the
//! one place a destructive call is held even when the mode default would allow.
//! The ask is waived for a scratch-only removal under a fence, for a single
//! command a content-scoped rule names, and for an exact pre-approved call.

use std::sync::Arc;

use houyicoder_api::sandbox::{Containment, FenceAxis};
use houyicoder_api::tool::is_shell_tool;

use super::writes_confined;
use crate::compound::removes_only_temp;
use crate::decision::{AskReason, AskSource, Decision};
use crate::mode::{PermissionMode, ToolRequest};
#[cfg(test)]
use crate::pipeline::Immunity;
use crate::pipeline::attribution::{assess_destructive, describe_destructive_scan};
use crate::pipeline::{GateCtx, Stage, Validator, consent_allows};
use crate::rule::{Effect, RuleContent};
use crate::shell::{ShellCommand, ShellScan, canonical_scan, stage_runs_interpreter_code};
/// Programs whose run destroys files or escalates privileges. The scan matches
/// them in command position: a verb inside a quoted search pattern is data the
/// shell passes to another program, not a call.
const DESTRUCTIVE_PROGRAMS: &[&str] = &[
    "dd", "doas", "pkexec", "rm", "rmdir", "su", "sudo", "truncate", "unlink",
];

/// The launchers that run the following command with elevated privileges. A
/// call headed by one, even with no following program spelled after its own
/// options, opens a root shell, so it is held for a human by the tier.
pub(crate) const PRIVILEGE_LAUNCHERS: &[&str] = &["sudo", "su", "doas", "pkexec"];

/// Programs that overwrite raw devices or truncate files in place.
pub(crate) const RAW_WRITE_PROGRAMS: &[&str] = &["dd", "truncate"];

/// rm / sudo / un-attestable redirects and substitution. Consent-overridable.
pub struct DestructiveCommandValidator {
    containment: Option<Arc<dyn Containment>>,
}

impl DestructiveCommandValidator {
    pub fn new(containment: Option<Arc<dyn Containment>>) -> Self {
        Self { containment }
    }
}

impl Validator for DestructiveCommandValidator {
    fn name(&self) -> &'static str {
        "destructive_command"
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
        true
    }
    fn check(&self, req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> Option<Decision> {
        if !should_ask_destructive(req.tool_name, ctx.content) {
            return None;
        }
        if ctx.mode == PermissionMode::Auto && temp_removal_exempt(ctx.content, &self.containment) {
            return None;
        }
        // A single command a content-scoped rule allows runs without the ask,
        // the same waiver the git checkpoint honors. The rule must name the
        // command itself (a Prefix or Exact scope) rather than a tool-level
        // Allow that covers every bash call, so a broad Allow never lets a
        // destructive command through. A later validator still holds a
        // protected path or a fence escape, so the waiver never reaches those.
        // A compound is excluded because a prefix rule that matches its first
        // segment says nothing about the commands chained after it.
        if ctx.segments.len() == 1
            && !canonical_scan(ctx.content).opaque_code()
            && !stage_runs_interpreter_code(ctx.content)
            && allowed_by_content_rule(req, ctx)
        {
            return None;
        }
        if consent_allows(req, ctx) {
            return None;
        }
        let scan = canonical_scan(ctx.content);
        let assessment = assess_destructive(
            &scan,
            writes_confined(&self.containment),
            network_confined(&self.containment),
        );
        Some(Decision::Ask(AskReason {
            source: AskSource::Detection,
            validator: self.name(),
            detail: describe_destructive_scan(&scan, &assessment),
            tier: Some(assessment.tier),
            containment_note: None,
        }))
    }
}

fn network_confined(containment: &Option<Arc<dyn Containment>>) -> bool {
    containment
        .as_ref()
        .is_some_and(|c| c.capability().confines(FenceAxis::Network))
}

/// Destructive verbs (rm, sudo, dd, …) escalate to Ask even when the mode
/// default would Allow. Consent-overridable for an exact pre-approved call.
/// Un-attestable constructs (redirect, substitution) are escalated by the
/// compound validator, not here: destructive means a destructive program.
pub(super) fn should_ask_destructive(tool_name: &str, content: &str) -> bool {
    if !is_shell_tool(tool_name) {
        return false;
    }
    if content.is_empty() {
        return false;
    }
    let scan = canonical_scan(content);
    // Code the scan cannot read as a program that only reads can do whatever
    // a program can, including delete files.
    scan.opaque_code() || destructive_command(&scan).is_some()
}

/// Whether the only effect the scan can read is a removal of scratch files,
/// under a fence that bounds where a write lands. The exemption rests on the
/// scan having read every command: code it cannot read rides along with a
/// removal without being covered by it, so such a command is not exempt.
fn temp_removal_exempt(content: &str, containment: &Option<Arc<dyn Containment>>) -> bool {
    !canonical_scan(content).opaque_code()
        && removes_only_temp(content, writes_confined(containment))
}

/// The first destructive invocation the scan found. An escalated invocation
/// counts whatever it runs: the launcher's privilege is the risk.
fn destructive_command(scan: &ShellScan) -> Option<&ShellCommand> {
    scan.commands()
        .iter()
        .find(|command| command.is_one_of(DESTRUCTIVE_PROGRAMS) || command.escalated().is_some())
}

/// Whether a content scope names the command rather than covering every call,
/// and whether the scope ends at a command word boundary. A Prefix or Exact
/// with a non-empty value names the command it matches, but a partial word such
/// as r, which starts_with also matches for rm, does not name the program; a
/// Glob (the form a star produces) matches everything. Any of those is a
/// tool-level allow wearing a scope and must never waive a destructive command.
fn content_names_command(content: &RuleContent, command: &str) -> bool {
    match content {
        RuleContent::Prefix(value) | RuleContent::Exact(value) => {
            let value = value.trim_end();
            !value.is_empty()
                && command.starts_with(value)
                && command[value.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace())
        }
        RuleContent::Glob(_) => false,
    }
}

/// Whether a content-scoped rule, not a bare tool-level allow, is what lets
/// this command run. A rule that names the command (a Prefix or Exact scope
/// that matches whole command words) says the user allowed that command; a
/// tool-level Allow with no scope, or a catch-all scope such as a star or a
/// partial word such as r, says only that bash may run at all, which must never
/// stand in for allowing a destructive command. A later Deny still wins, so this
/// reads the deciding verdict the same way the rule matcher does.
fn allowed_by_content_rule(req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> bool {
    if ctx.rules.iter().any(|rule| {
        rule.action.eq_ignore_ascii_case(req.tool_name)
            && rule.effect == Effect::Deny
            && rule
                .content
                .as_ref()
                .is_none_or(|c| c.matches_rule(req.tool_name, ctx.content, Effect::Deny))
    }) {
        return false;
    }
    let mut decided = None;
    for rule in ctx.rules {
        if !rule.action.eq_ignore_ascii_case(req.tool_name) || rule.is_legacy_allow_prefix() {
            continue;
        }
        if rule.content.as_ref().is_some_and(|c| {
            content_names_command(c, ctx.content)
                && c.matches_rule(req.tool_name, ctx.content, Effect::Allow)
        }) {
            decided = Some(rule.effect);
        }
    }
    decided == Some(Effect::Allow)
}
