//! The tier a network ask carries. A call that sends local work out never
//! auto-approves, and neither does one the read walk cannot prove only reads; a
//! plain read stays a glance. A remembered answer or a user glance rule about a
//! single git network call softens that call to a glance, under the same scope
//! guards, so one remembered remote or one glance rule never covers a compound,
//! an arbitrary host, or a destructive push.

use crate::compound::{is_literal_output_segment, is_readonly_compound, split_compound};
use crate::decision::{AskTier, RiskTier};
use crate::git_safety::{collect_git_ask_subcommands, git_targets_outside_root};
use crate::mode::ToolRequest;
use crate::pipeline::GateCtx;
use crate::rule::{Effect, Rule, RuleContent, root_relative_content};
use crate::shell::canonical_scan;

use houyicoder_api::sandbox::Containment;
use std::path::PathBuf;

use super::egress_read::reads_network;
use super::egress_send::egress_sends_work;
use super::{GIT_NETWORK_SUBCOMMANDS, egress_names_external_source};

/// The session boundary a shell call runs in, when a fence is attached.
/// Production always attaches one, so a call pointed outside it reaches a
/// different repository than the one the user trusts.
fn boundary_root(containment: Option<&dyn Containment>) -> Option<PathBuf> {
    containment
        .and_then(|c| c.boundary_root())
        .map(|root| root.to_path_buf())
}

/// The autonomy level for a network ask. A call that sends local work out (a
/// push, a publish, an upload, a transfer, or a request carrying a body) never
/// auto-approves, and neither does one the read walk cannot prove only reads. A
/// plain read or fetch stays a glance.
///
/// A single git network call the user asked to glance also counts down. The
/// guards match the remembered-subcommand waiver (one command, no explicit
/// destination, no destructive push), so a glance rule for one remote never
/// softens a compound, an arbitrary host, or a forced push.
pub(super) fn egress_tier(
    content: &str,
    req: &ToolRequest<'_>,
    ctx: &GateCtx<'_>,
    containment: Option<&dyn Containment>,
) -> RiskTier {
    // A call pointed at another repository or at an arbitrary program is not the
    // trusted workspace, so it never softens to a glance, whatever rule would
    // otherwise cover its subcommand.
    if git_targets_outside_root(content, boundary_root(containment).as_deref()) {
        return RiskTier::Confirm;
    }
    // An ordinary push that names no external destination and carries no
    // history-rewriting flag counts down at a glance. A destructive push is
    // held at confirm by the checkpoint validator instead, so this only
    // softens a plain append.
    if is_plain_push(req, ctx, containment) {
        return RiskTier::Countdown;
    }
    if has_countdown_ask_rule(req, ctx, containment) {
        return RiskTier::Countdown;
    }
    if egress_sends_work(content) || !reads_network(content) {
        return RiskTier::Confirm;
    }
    RiskTier::Countdown
}

/// Whether a command is one plain git push: a single call whose destination is
/// the repository's configured remote and whose flags rewrite no remote
/// history. Such a push only appends to a branch the user already publishes, so
/// it may count down unattended. A compound, an explicit host, or a force,
/// prune, delete, or mirror flag is not this shape and stays a hard confirm.
///
/// The destination and transport guards reuse the remembered-subcommand waiver:
/// a single network subcommand with no external source. The destructive guard
/// reads the same push classifier the checkpoint validator uses, so the two
/// never disagree about which push a plain one is.
fn is_plain_push(
    req: &ToolRequest<'_>,
    ctx: &GateCtx<'_>,
    containment: Option<&dyn Containment>,
) -> bool {
    if git_network_subcommand(ctx.content, containment) != Some("push") {
        // An agent habitually suffixes a push with a read-only consumer, as in
        // git push origin dev 2>&1 | tail or git push; echo EXIT. The push is
        // still the only effectful segment, so treat it as the plain push it is
        // as long as every other segment only reads and prints.
        if !push_with_readonly_tail(ctx.content, containment) {
            return false;
        }
    }
    // A destructive push produces a checkpoint word, so an empty set here means
    // the push carries no force, prune, delete, mirror, or ref deletion.
    collect_git_ask_subcommands(req.tool_name, ctx.content).is_empty()
}

/// Whether a command is one plain git push joined to read-only output stages.
///
/// The whole command is split at the shell separators a compound uses, a leading
/// move into the session root is dropped, and exactly one stage must be a plain
/// git push. Every other stage must print literal text or read only, so a
/// second effectful or network command, a forced push, or an external source
/// keeps the whole command a hard confirm.
fn push_with_readonly_tail(content: &str, containment: Option<&dyn Containment>) -> bool {
    let stripped = containment
        .and_then(|c| c.boundary_root())
        .and_then(|root| root_relative_content(content, &root))
        .unwrap_or_else(|| content.to_string());
    if egress_names_external_source(&stripped) {
        return false;
    }
    let segments = split_compound(&stripped);
    let mut push_seen = false;
    for segment in &segments {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_plain_push_segment(trimmed) {
            if push_seen {
                // Two pushes is not the plain single-append shape.
                return false;
            }
            push_seen = true;
            continue;
        }
        if !is_readonly_output(trimmed) {
            return false;
        }
    }
    push_seen
}

/// Whether one stage is a plain git push naming the configured remote.
fn is_plain_push_segment(segment: &str) -> bool {
    let scan = canonical_scan(segment);
    let [only] = scan.commands() else {
        return false;
    };
    let Some((subcommand, _)) = only.git_subcommand() else {
        return false;
    };
    subcommand.eq_ignore_ascii_case("push")
}

/// Whether a non-push stage only consumes output or reads without touching the
/// network. A second network call (a fetch, a pull, a remote query) is not a
/// read-only consumer of the push, so it keeps the whole command at confirm.
fn is_readonly_output(segment: &str) -> bool {
    if is_literal_output_segment(segment) {
        return true;
    }
    if reads_network(segment) {
        return false;
    }
    is_readonly_compound(&[segment])
}

/// Whether the session remembers an allow rule for this network subcommand.
///
/// Only a rule that names the subcommand counts. A tool-level allow says the
/// shell may run, not that it may reach the network, so reading it here would
/// turn one broad allow into standing egress consent.
pub(super) fn remembered_network_subcommand(
    req: &ToolRequest<'_>,
    ctx: &GateCtx<'_>,
    containment: Option<&dyn Containment>,
) -> bool {
    // A call pointed at another repository or an arbitrary program is never
    // covered by a remembered answer about this workspace's remote.
    if git_targets_outside_root(ctx.content, boundary_root(containment).as_deref()) {
        return false;
    }
    let Some(subcommand) = git_network_subcommand(ctx.content, containment) else {
        return false;
    };
    last_subcommand_rule(req, ctx, subcommand).is_some_and(|rule| rule.effect == Effect::Allow)
}

/// Whether the user set a glance ask rule on this exact git network subcommand,
/// under the same guards the remembered-subcommand waiver uses: a single git
/// call, no explicit destination, and no destructive push.
///
/// The tier check is last-match-wins by construction: rule_tier is the deciding
/// ask rule's own level, computed the same way the effect matcher picks the
/// winner. Requiring it to be glance means a later override that raises the
/// subcommand to confirm is already reflected, so an earlier glance rule never
/// softens it.
fn has_countdown_ask_rule(
    req: &ToolRequest<'_>,
    ctx: &GateCtx<'_>,
    containment: Option<&dyn Containment>,
) -> bool {
    let Some(subcommand) = git_network_subcommand(ctx.content, containment) else {
        return false;
    };
    // A destructive push is held at confirm by the checkpoint validator; never
    // soften it even if a glance rule names the bare push prefix.
    if !collect_git_ask_subcommands(req.tool_name, ctx.content).is_empty() {
        return false;
    }
    // The deciding tier must be glance (last-match-wins, so a later confirm
    // override is already reflected), and the last rule for this subcommand is
    // that glance ask, so a glance for another subcommand never softens this.
    ctx.rule_tier == Some(AskTier::Countdown)
        && last_subcommand_rule(req, ctx, subcommand)
            .is_some_and(|rule| rule.effect == Effect::Ask && rule.tier == Some(AskTier::Countdown))
}

/// The last rule whose prefix names this git subcommand, or None when no rule
/// does. The last match wins, the same order the effect matcher uses, so a later
/// override on the same prefix decides over an earlier one.
fn last_subcommand_rule<'a>(
    req: &ToolRequest<'_>,
    ctx: &'a GateCtx<'a>,
    subcommand: &str,
) -> Option<&'a Rule> {
    let prefix = format!("git {subcommand}");
    ctx.rules.iter().rev().find(|rule| {
        rule.action.eq_ignore_ascii_case(req.tool_name)
            && matches!(&rule.content, Some(RuleContent::Prefix(p)) if *p == prefix)
    })
}

/// The network git subcommand a command runs when it is a single git call naming
/// no explicit destination, or None otherwise. A remembered answer about a
/// remote, or a glance rule keyed on the subcommand, says nothing about the other
/// commands a compound runs or a call to an arbitrary host, so only this shape is
/// covered.
///
/// An agent usually moves into the workspace first, so the command reads as
/// cd <root> && git push rather than a bare git push. The move into the session
/// root is stripped and the remainder read on its own, the same second pass
/// rule_effect and rule_tier make, so a rule set for the bare subcommand still
/// matches the form the agent actually runs.
fn git_network_subcommand(
    content: &str,
    containment: Option<&dyn Containment>,
) -> Option<&'static str> {
    if let Some(sub) = single_network_subcommand(content) {
        return Some(sub);
    }
    let stripped = containment
        .and_then(|c| c.boundary_root())
        .and_then(|root| root_relative_content(content, &root))?;
    single_network_subcommand(&stripped)
}

/// The network git subcommand of a command that is a single git call naming no
/// explicit destination, or None for a compound, an explicit host, or a
/// non-network subcommand.
fn single_network_subcommand(content: &str) -> Option<&'static str> {
    if egress_names_external_source(content) {
        return None;
    }
    let scan = canonical_scan(content);
    let [only] = scan.commands() else {
        return None;
    };
    let (subcommand, _) = only.git_subcommand()?;
    GIT_NETWORK_SUBCOMMANDS
        .iter()
        .find(|known| known.eq_ignore_ascii_case(subcommand))
        .copied()
}
