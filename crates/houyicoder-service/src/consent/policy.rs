//! What a yes-don't-ask verdict on one ask durably authorizes, and the verdict
//! options the approval card may therefore offer.
//!
//! The card and the consent router read this one decision, so the scope the
//! card promises is the scope that is installed. An ask whose scope cannot be
//! derived offers no remember option: a choice the gate would ignore is worse
//! than no choice.

use houyicoder_api::sandbox::BoundaryGrant;
use houyicoder_api::tool::is_shell_tool;
use houyicoder_permission::{
    Effect, NETWORK_EGRESS, Rule, RuleContent, Scope, egress_outputs_safe,
};
use houyicoder_protocol::acp_wire::{
    APPROVAL_NO_LABEL, APPROVAL_YES_LABEL, PermissionOption, PermissionOptionKind,
    format_remember_label,
};
use houyicoder_protocol::frontend::permission::{AskReason, AskSource};
use houyicoder_protocol::frontend::run::ApprovalScope;

/// What the session fence will do to the call the card describes, reduced to
/// the two facts the option list needs. Writes confinement decides whether a
/// command whose local output is bounded can be remembered at all; an egress
/// refusal decides whether a remembered destination is a promise the kernel
/// keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SandboxSummary {
    /// Whether the fence confines where writes land.
    pub writes_confined: bool,
    /// Whether the fence will refuse the egress this call asks for.
    pub egress_blocked: bool,
}

/// A fence that confines both filesystem axes and permits egress: the state
/// every path fence reports.
#[cfg(test)]
pub(crate) const FENCED: SandboxSummary = SandboxSummary {
    writes_confined: true,
    egress_blocked: false,
};

/// A fence that confines neither axis.
#[cfg(test)]
pub(crate) const UNFENCED: SandboxSummary = SandboxSummary {
    writes_confined: false,
    egress_blocked: false,
};

/// What an "always" verdict on one ask can durably authorize. The approval
/// card and the consent router both read this, so what the card promises is
/// what gets installed.
pub(crate) enum DurableGrant {
    /// Network destinations remembered for the session.
    Network(Vec<String>),
    /// A directory capability. The directories themselves are the grants the
    /// caller installs; this branch says the verdict has one to install and
    /// the card may therefore offer it.
    Directories,
    /// A durable rule.
    Rule(houyicoder_permission::Rule),
    /// Nothing durable: the call must be answered once.
    Once,
}

impl DurableGrant {
    /// The lifetime the card states and the install keeps. A destination or a
    /// git history rule lasts this session: the approval was about the work
    /// in progress, and the git rule already carries that scope. A directory
    /// capability outlives the session because the fence rehydrates it on the
    /// next start, and the restore drops it once the directory no longer
    /// names the same place. An ordinary command rule lands in the
    /// machine-local store, where the workspace lifetime restores it and a
    /// different checkout never inherits it.
    pub(crate) fn scope(&self) -> Option<ApprovalScope> {
        match self {
            Self::Once => None,
            Self::Network(_) => Some(ApprovalScope::Session),
            Self::Directories => Some(ApprovalScope::Workspace),
            Self::Rule(rule) => Some(match rule.scope {
                Scope::Session => ApprovalScope::Session,
                _ => ApprovalScope::Workspace,
            }),
        }
    }
}

/// The shorter of two lifetimes. The client's choice decides the lifetime the
/// install keeps, and it can only shorten what the grant plan allows; a client
/// that names a longer one than the plan supports still installs the plan's
/// lifetime.
fn shorter(choice: ApprovalScope, allowed: ApprovalScope) -> ApprovalScope {
    match (choice, allowed) {
        (ApprovalScope::Once, _) | (_, ApprovalScope::Once) => ApprovalScope::Once,
        (ApprovalScope::Session, _) | (_, ApprovalScope::Session) => ApprovalScope::Session,
        _ => ApprovalScope::Workspace,
    }
}

/// The lifetime an install keeps for this grant when the client chose choice:
/// nothing when the choice is once or the grant has no lifetime, otherwise the
/// shorter of the choice and the plan.
pub(crate) fn installed_scope(grant: &DurableGrant, choice: ApprovalScope) -> ApprovalScope {
    match grant.scope() {
        Some(allowed) => shorter(choice, allowed),
        None => ApprovalScope::Once,
    }
}

/// The durable authorization an "always" verdict on this ask would install.
/// None-reason asks resolve to Once: without the gate's reason the caller
/// cannot tell what the user is being asked about, so it must not promise a
/// durable grant.
///
/// A command whose local file output is only safe because the fence bounds it
/// cannot be remembered when the fence does not bound writes: the gate would
/// ask again, so the card must not offer the choice. A destination the fence
/// will refuse is refused here as well, for the same reason one step later:
/// the remembered entry would change nothing at execution time, so the card
/// would collect an answer the kernel overrules.
///
/// A directory-bounds ask takes its directories from the grants the caller is
/// about to install, not from the reason text: the card writes that text, and
/// reading a path back out of prose installs whatever the wording happens to
/// contain. Every grant is listed, because the install covers all of them.
pub(crate) fn durable_grant(
    tool_name: &str,
    input: &serde_json::Value,
    reason: Option<&AskReason>,
    sandbox: SandboxSummary,
    grants: &[BoundaryGrant],
) -> DurableGrant {
    let Some(reason) = reason else {
        return DurableGrant::Once;
    };
    if reason.source == AskSource::SystemSafety {
        return DurableGrant::Once;
    }
    if matches!(
        reason.validator.as_str(),
        "path-bounds" | "directory-capability"
    ) {
        return if grants.is_empty() {
            DurableGrant::Once
        } else {
            DurableGrant::Directories
        };
    }
    if is_shell_tool(tool_name) && reason.validator == NETWORK_EGRESS {
        // A destination is not a command rule: the network check recognizes
        // programs, not hosts, so a remembered destination is its own entry.
        // A fence that refuses the egress keeps the ask single-shot.
        if sandbox.egress_blocked {
            return DurableGrant::Once;
        }
        let command = houyicoder_permission::input_content(tool_name, Some(input));
        if !egress_outputs_safe(&command, sandbox.writes_confined) {
            return DurableGrant::Once;
        }
        if let Some(scopes) =
            houyicoder_permission::egress_scope_list(&command, sandbox.writes_confined)
            && !scopes.is_empty()
        {
            return DurableGrant::Network(scopes);
        }
        // A remote git call names a configured remote rather than one URL, so
        // there is no destination to remember. The answer that fits is a
        // session rule for that subcommand, offered only while the call names
        // no destination of its own: remembering a configured remote must not
        // cover a later call to an arbitrary host.
        if !houyicoder_permission::egress_names_external_source(&command)
            && let Some(subcommand) = houyicoder_permission::egress_remote_subcommand(&command)
            && let Ok(rule) = Rule::with_content(
                tool_name,
                RuleContent::Prefix(format!("git {subcommand}")),
                Effect::Allow,
            )
        {
            return DurableGrant::Rule(rule.with_scope(Scope::Session));
        }
        // A shape no destination can be derived for keeps a single answer.
        // The remembered rule this module can build names the program, not the
        // command, so offering it would turn one answered request into
        // standing egress consent for every request through that program.
        return DurableGrant::Once;
    }
    // The four history-moving git subcommands shadow their builtin ask rule
    // for this session only: the approval is about one commit, not about every
    // future one.
    let command = houyicoder_permission::input_content(tool_name, Some(input));
    if let Some(git_cmd) = houyicoder_permission::classify_git_subcommand(tool_name, &command) {
        if matches!(git_cmd, "commit" | "rebase" | "reset" | "tag")
            && let Ok(rule) = Rule::with_content(
                "bash",
                RuleContent::Prefix(format!("git {git_cmd}")),
                Effect::Allow,
            )
        {
            return DurableGrant::Rule(rule.with_scope(Scope::Session));
        }
        return DurableGrant::Once;
    }
    // A remembered command is a preference about this machine's workspace,
    // not a policy the repository should carry: it lands in the machine-local
    // store, where the workspace lifetime can restore it and where a different
    // checkout never inherits it.
    match consent_rule_for(tool_name, input) {
        Some(rule) => DurableGrant::Rule(rule.with_scope(Scope::Local)),
        None => DurableGrant::Once,
    }
}

/// Build the durable rule a remember answer on this call installs. Bash-family
/// tools scope to a command prefix (compound or destructive commands yield
/// None, so the call is approved this once only); the skill tool scopes to the
/// skill name; other tools get a content-less rule. The caller decides the
/// lifetime and the store, not this function.
pub(crate) fn consent_rule_for(
    tool_name: &str,
    input: &serde_json::Value,
) -> Option<houyicoder_permission::Rule> {
    if is_shell_tool(tool_name) {
        let command = houyicoder_permission::input_content(tool_name, Some(input));
        let prefix = houyicoder_permission::bash_always_allow_prefix(&command)?;
        Rule::with_content(tool_name, RuleContent::Prefix(prefix), Effect::Allow).ok()
    } else if tool_name.eq_ignore_ascii_case("skill") {
        // Scope to the specific skill name, not a blanket tool-level rule, and
        // land at Local (machine-local) so a skill approval never travels
        // with the repo. A missing skill name installs nothing durable.
        let skill = input.get("skill").and_then(|v| v.as_str())?;
        Rule::with_content(
            tool_name,
            RuleContent::Exact(skill.to_string()),
            Effect::Allow,
        )
        .ok()
        .map(|r| r.with_scope(Scope::Local))
    } else {
        Rule::new(tool_name, Effect::Allow).ok()
    }
}

/// The directories a remember option names, taken from every grant the
/// verdict would install. One grant is listed in full; a longer list keeps
/// its first two and counts the rest, so the row stays one line while the
/// count still says the install reaches further.
fn directory_label(grants: &[BoundaryGrant]) -> Option<String> {
    let listed: Vec<String> = grants
        .iter()
        .map(|grant| grant.directory.display().to_string())
        .collect();
    match listed.split_first() {
        None => None,
        Some((first, [])) => Some(first.clone()),
        Some((first, [second])) => Some(format!("{first}, {second}")),
        Some((first, [second, rest @ ..])) => {
            Some(format!("{first}, {second} (+{} more)", rest.len()))
        }
    }
}

/// The human-readable target the remember option names after "don't ask
/// again for": the program prefix a command rule matches, a skill name, or
/// the destinations a network grant remembers. Stars and wildcard markers
/// stay out of the label because the reader sees a sentence, not a rule
/// pattern.
fn durable_target(
    tool_name: &str,
    grant: &DurableGrant,
    grants: &[BoundaryGrant],
) -> Option<String> {
    match grant {
        DurableGrant::Once => None,
        DurableGrant::Network(scopes) => match scopes.as_slice() {
            [] => None,
            [one] => Some(one.clone()),
            [first, second] => Some(format!("{first}, {second}")),
            [first, second, rest @ ..] => Some(format!("{first}, {second} (+{} more)", rest.len())),
        },
        DurableGrant::Directories => directory_label(grants),
        DurableGrant::Rule(rule) => match &rule.content {
            Some(RuleContent::Prefix(prefix)) => Some(format!("{prefix} commands")),
            Some(RuleContent::Exact(value)) => {
                if tool_name.eq_ignore_ascii_case("skill") {
                    Some(format!("skill {value}"))
                } else {
                    Some(value.clone())
                }
            }
            // A glob pattern reads as rule syntax, not a sentence, so it
            // yields no target and the remember option is not offered.
            Some(RuleContent::Glob(_)) => None,
            None => Some(format!("{} calls", rule.action)),
        },
    }
}

/// The full remember label: the named target and the lifetime the grant
/// lasts, built by the one formatter the card and the ACP wire share.
fn durable_label(
    tool_name: &str,
    grant: &DurableGrant,
    grants: &[BoundaryGrant],
) -> Option<String> {
    let target = durable_target(tool_name, grant, grants)?;
    let scope = grant.scope()?;
    Some(format_remember_label(&target, scope))
}

/// The option id that approves this one call.
pub(crate) const ALLOW_ONCE: &str = "allow_once";
/// The option id that approves and installs the plan's durable grant.
pub(crate) const ALLOW_ALWAYS: &str = "allow_always";
/// The option id that refuses this one call.
pub(crate) const REJECT_ONCE: &str = "reject_once";

/// The verdict options the card offers for this ask. The remember option is
/// present only when the server can install the scope it names, so the card
/// never offers a choice the gate would ignore.
pub(crate) fn approval_options(
    tool_name: &str,
    input: &serde_json::Value,
    reason: Option<&AskReason>,
    sandbox: SandboxSummary,
    grants: &[BoundaryGrant],
) -> Vec<PermissionOption> {
    let mut options = vec![PermissionOption {
        option_id: ALLOW_ONCE.into(),
        name: APPROVAL_YES_LABEL.into(),
        kind: PermissionOptionKind::AllowOnce,
        scope: None,
        meta: None,
    }];
    let grant = durable_grant(tool_name, input, reason, sandbox, grants);
    if let Some(label) = durable_label(tool_name, &grant, grants) {
        options.push(PermissionOption {
            option_id: ALLOW_ALWAYS.into(),
            name: label,
            kind: PermissionOptionKind::AllowAlways,
            scope: grant.scope(),
            meta: None,
        });
    }
    options.push(PermissionOption {
        option_id: REJECT_ONCE.into(),
        name: APPROVAL_NO_LABEL.into(),
        kind: PermissionOptionKind::RejectOnce,
        scope: None,
        meta: None,
    });
    options
}
