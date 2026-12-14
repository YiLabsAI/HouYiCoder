//! Mapping between a permission rule's wire form and its engine form at the
//! service boundary. The wire path is the single write authority, so a rule the
//! frontend authored round-trips through here unchanged, including its content
//! scope, prompt level, and persistence destination.

use houyicoder_permission::{AskTier, Effect, Rule, RuleContent, Scope};
use houyicoder_protocol::frontend::permission::{
    PermissionAskTier, PermissionEffect, PermissionRule, PermissionRuleContent, RuleDestination,
};

/// Map a wire rule back to the engine form at the service boundary so the
/// server applies exactly the rule the frontend authored — including a bash
/// prefix-scoped content rule, not the blanket tool-allow the server would
/// otherwise reconstruct, and the rule's persistence scope (destination).
/// Inverse of permission_rule_to_wire; the wire path is the single write
/// authority.
pub(crate) fn permission_rule_from_wire(
    rule: &PermissionRule,
) -> Result<houyicoder_permission::Rule, houyicoder_permission::ModeError> {
    let effect = match rule.effect {
        PermissionEffect::Allow => Effect::Allow,
        PermissionEffect::Reject => Effect::Deny,
        PermissionEffect::Ask => Effect::Ask,
    };
    let content = rule.content.as_ref().map(|c| match c {
        PermissionRuleContent::Exact { value } => RuleContent::Exact(value.clone()),
        PermissionRuleContent::Prefix { value } => RuleContent::Prefix(value.clone()),
        PermissionRuleContent::Glob { value } => RuleContent::Glob(value.clone()),
    });
    let scope = wire_destination_to_scope(rule.destination);
    let tier = match rule.tier {
        Some(PermissionAskTier::Countdown) => Some(AskTier::Countdown),
        Some(PermissionAskTier::Confirm) => Some(AskTier::Confirm),
        None => None,
    };
    let mut engine_rule = match content {
        Some(c) => Rule::with_content(&rule.action, c, effect)?,
        None => Rule::new(&rule.action, effect)?,
    };
    engine_rule.tier = tier;
    Ok(engine_rule.with_scope(scope))
}

/// Map a durable engine rule to the wire form, including its persistence
/// scope (destination) so the /permissions Add flow's pick round-trips.
pub(crate) fn permission_rule_to_wire(rule: &houyicoder_permission::Rule) -> PermissionRule {
    let effect = match rule.effect {
        Effect::Allow => PermissionEffect::Allow,
        Effect::Deny => PermissionEffect::Reject,
        Effect::Ask => PermissionEffect::Ask,
    };
    let content = rule.content.as_ref().map(|c| match c {
        RuleContent::Exact(v) => PermissionRuleContent::Exact { value: v.clone() },
        RuleContent::Prefix(v) => PermissionRuleContent::Prefix { value: v.clone() },
        RuleContent::Glob(v) => PermissionRuleContent::Glob { value: v.clone() },
    });
    PermissionRule {
        action: rule.action.clone(),
        content,
        effect,
        tier: rule.tier.map(|t| match t {
            AskTier::Countdown => PermissionAskTier::Countdown,
            AskTier::Confirm => PermissionAskTier::Confirm,
        }),
        destination: scope_to_wire_destination(rule.scope),
    }
}

/// Map a wire destination to the engine persistence scope. Identity: user,
/// project, local.
fn wire_destination_to_scope(d: RuleDestination) -> houyicoder_permission::Scope {
    match d {
        RuleDestination::User => Scope::User,
        RuleDestination::Project => Scope::Project,
        RuleDestination::Local => Scope::Local,
        RuleDestination::Session => Scope::Session,
        RuleDestination::Builtin => Scope::Builtin,
    }
}

/// Inverse of wire_destination_to_scope.
fn scope_to_wire_destination(s: houyicoder_permission::Scope) -> RuleDestination {
    match s {
        Scope::User => RuleDestination::User,
        Scope::Project => RuleDestination::Project,
        Scope::Local => RuleDestination::Local,
        Scope::Session => RuleDestination::Session,
        Scope::Builtin => RuleDestination::Builtin,
    }
}
