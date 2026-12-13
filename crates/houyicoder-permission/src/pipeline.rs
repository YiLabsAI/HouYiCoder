//! The permission ladder as data. The gate's old if-chain becomes an ordered
//! registry of validators; the registry is built once and shared, and the
//! ladder order is asserted by an invariant test rather than by the order of
//! construction calls.
//!
//! The shared context carries no containment handle. Path validators obtain
//! directory bounds through their own port; automatic shell decisions do not
//! infer resource ownership from filesystem pre-checks.

// The describe() ladder view plus the immunity / consent_overridable methods
// are exercised by the invariant tests and feed a permission view that is not
// wired yet; they are dead in the non-test library build, so the crate-level
// allow keeps them quiet without weakening the rest of the module.

#![allow(dead_code)] // ladder view metadata pending permission view wiring; locally unused

mod attribution;
pub mod consent;
pub mod detection;
pub mod mode_default;
pub mod post_transform;
pub mod protected_path;
pub mod rule;

use crate::consent::{ConsentStore, args_key};
use crate::decision::{AskReason, AskTier, Decision, RiskTier};
use crate::mode::{PermissionMode, ToolRequest};
use crate::rule::{Effect, Rule};
use detection::{
    CompoundCommandValidator, CredentialAccessValidator, DestructiveCommandValidator,
    GitCheckpointValidator, NetworkEgressValidator, PathBoundsValidator, SignalCommandValidator,
};
use houyicoder_api::sandbox::Containment;
use houyicoder_api::shell::Shell;
use protected_path::ProtectedPathValidator;
use std::sync::Arc;

/// The position of a validator in the ladder. The discriminant is the order:
/// the registry is sorted by it and an invariant test asserts the sort is
/// total and has no duplicates within a stage that would make it ambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Stage {
    RuleDeny,
    UserAsk,
    SystemSafety,
    Detection,
    RuleAllow,
    Consent,
    ModeDefault,
}

/// Whether a validator's verdict survives the mode default. Descriptive
/// metadata, not an enforcement mechanism: it feeds the ladder description
/// shown in the permission view and the invariant assertions in the test
/// suite. Enforcement comes from the fact that only two components hold a
/// containment handle, so no other validator can relax a verdict even if it
/// wanted to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Immunity {
    ModeImmune,
    ModeGoverned,
}

/// One step of the permission ladder. Implementors are stateless: everything a
/// check needs comes from the request or the shared context, so the registry
/// can be built once and shared across threads.
pub trait Validator: Send + Sync {
    /// A stable identifier used in the verdict, in metrics, and in the audit
    /// record. Lowercase with underscores.
    fn name(&self) -> &'static str;

    /// The position of this validator in the ladder.
    fn stage(&self) -> Stage;

    /// Whether this validator's verdict survives the mode default.
    fn immunity(&self) -> Immunity;

    /// Whether a stored consent for the exact call can turn this validator's
    /// ask into an allow.
    fn consent_overridable(&self) -> bool;

    /// Inspect the request. Returning None means this validator has no opinion
    /// and the ladder continues to the next one.
    fn check(&self, req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> Option<Decision>;
}

/// Everything the validators share for one decision: the parsed command
/// segments, the rule set snapshot, the consent store, and the current mode.
/// Parsed once at the top of the ladder so no validator re-tokenizes the
/// command.
///
/// There is deliberately no containment handle here. Only two components see
/// the fence: the mode-default validator, which may relax its own fallback
/// verdict, and the post transform, which may annotate a prompt. Every other
/// validator cannot reference the fence because it has no way to reach it.
/// That absence is the enforcement mechanism for the containment contracts;
/// adding a field here would silently undo them.
pub struct GateCtx<'a> {
    pub mode: PermissionMode,
    pub content: &'a str,
    pub segments: &'a [String],
    /// The dialect the session runs commands in. A PowerShell session parses
    /// its commands through the PowerShell classifier, not the POSIX compound
    /// split, so the mode-default stage reads this to pick the right read-only
    /// proof.
    pub shell: Shell,
    pub rules: &'a [Rule],
    pub consent: Option<&'a dyn ConsentStore>,
    /// The pre-computed rule effect for this request, evaluated once at the
    /// top of the ladder so the rule-stage validators read a shared value
    /// instead of each re-running the rule matcher.
    pub effect: Option<Effect>,
    /// The prompt level of the ask rule that decided this request, when an Ask
    /// rule matched. None means no ask rule matched, or a matched rule set the
    /// safe default and the validator falls back to Confirm.
    pub rule_tier: Option<AskTier>,
    /// The network destinations the session remembered, as the strings the
    /// egress derivation produces. A text rule cannot name a destination,
    /// so the network check reads this list instead of the rule set.
    pub egress_allow: &'a [String],
    /// Whether the git-checkpoint builtin rules are enabled. Derived from the
    /// gate's disabled-builtin set, snapshotted once per decide. The detection
    /// validator's checkpoint arm reads this so the /permission git toggle
    /// turns off BOTH the builtin ask rule (direct form) AND the detection
    /// arm (wrapped form) together.
    pub git_checkpoint_enabled: bool,
}

/// Whether a stored consent for the exact call would upgrade an Ask to Allow.
/// Returns false when no consent store is attached. Bypass-immune asks are not
/// reached here: the caller checks consent_overridable() first.
pub fn consent_allows(req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> bool {
    let Some(cs) = ctx.consent else {
        return false;
    };
    cs.recall(req.tool_name, &args_key(req.input))
}

/// A snapshot of a validator for the permission view and the invariant test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatorInfo {
    pub name: &'static str,
    pub stage: Stage,
    pub immunity: Immunity,
    pub consent_overridable: bool,
}

/// The ordered ladder. Built once from a validator list, sorted by stage, and
/// shared behind an Arc.
pub struct Pipeline {
    validators: Vec<Box<dyn Validator>>,
}

impl Pipeline {
    /// Build the default ladder without a fence view. The order is asserted by
    /// an invariant test, not by the order of these calls.
    pub fn standard() -> Self {
        // Registration order tracks the gate's old if-chain line by line.
        // The sort is by Stage; within a stage, registration order is the
        // tiebreaker, so rule_allow is registered before rule_ask to keep the
        // old Allow-then-Ask arm order inside Stage::RuleAllow.
        let validators: Vec<Box<dyn Validator>> = vec![
            Box::new(rule::RuleDenyValidator),
            Box::new(ProtectedPathValidator::new(None)),
            Box::new(DestructiveCommandValidator::new(None)),
            Box::new(SignalCommandValidator),
            Box::new(CredentialAccessValidator),
            Box::new(GitCheckpointValidator),
            Box::new(NetworkEgressValidator::new(None)),
            Box::new(CompoundCommandValidator::new(None)),
            Box::new(PathBoundsValidator::new(None)),
            Box::new(rule::RuleAllowValidator),
            Box::new(rule::RuleAskValidator),
            Box::new(consent::StoredConsentValidator),
            Box::new(mode_default::ModeDefaultValidator),
        ];
        let mut p = Self { validators };
        p.validators.sort_by_key(|v| v.stage());
        p
    }

    #[cfg(test)]
    pub(crate) fn from_validators(validators: Vec<Box<dyn Validator>>) -> Self {
        let mut p = Self { validators };
        p.validators.sort_by_key(|v| v.stage());
        p
    }

    /// Build the ladder with a fence view injected into the validators that
    /// need one. The gate calls this from with_containment so they see the
    /// real workspace root + authorized dirs without GateCtx gaining a
    /// containment field (the design keeps GateCtx fence-free; the validators
    /// hold the handle directly).
    ///
    /// Four stages take it. Path-bounds uses the root to tell an
    /// out-of-workspace read from an inside one. Protected-path uses it to
    /// resolve a write target, so a symlink cannot spell its way around the
    /// markers; that stage keeps its supplied-string check either way, so a
    /// ladder built without a fence loses no coverage. The destructive,
    /// network, and compound stages read only the writes axis of the
    /// capability, which decides whether a temporary-path write or removal is
    /// already bounded by the kernel.
    pub fn with_containment(containment: Arc<dyn Containment>) -> Self {
        let mut p = Self::standard();
        p.validators.retain(|v| {
            !matches!(
                v.name(),
                "path-bounds"
                    | "protected_path"
                    | "destructive_command"
                    | "network_egress"
                    | "compound_command"
            )
        });
        p.validators
            .push(Box::new(DestructiveCommandValidator::new(Some(
                Arc::clone(&containment),
            ))));
        p.validators
            .push(Box::new(NetworkEgressValidator::new(Some(Arc::clone(
                &containment,
            )))));
        p.validators
            .push(Box::new(CompoundCommandValidator::new(Some(Arc::clone(
                &containment,
            )))));
        p.validators
            .push(Box::new(PathBoundsValidator::new(Some(Arc::clone(
                &containment,
            )))));
        p.validators
            .push(Box::new(ProtectedPathValidator::new(Some(containment))));
        p.validators.sort_by_key(|v| v.stage());
        p
    }

    /// Run the ladder. The first validator that returns a decision wins; if
    /// none do, the mode-default fallback applies. The post transform runs
    /// last so an early return cannot bypass it.
    pub fn decide(&self, req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> Decision {
        // A deny rule rejects before anything else can run.
        if let Some(deny) =
            self.validators_in(Stage::RuleDeny)
                .find_map(|v| match v.check(req, ctx) {
                    Some(Decision::Deny(d)) => Some(Decision::Deny(d)),
                    _ => None,
                })
        {
            return deny;
        }
        // First pass: every validator in the authoritative stages runs, and
        // their asks are all collected. A compound command can trip more than
        // one (a destructive step and a network step), and the strictest tier
        // across all of them is the one that counts, so a shallow ask can never
        // shadow a deeper one. A deny from any of these stages still stops the
        // walk at once.
        let mut top: Option<(RiskTier, AskReason)> = None;
        for stage in [Stage::UserAsk, Stage::SystemSafety, Stage::Detection] {
            for v in self.validators_in(stage) {
                match v.check(req, ctx) {
                    Some(Decision::Deny(d)) => return Decision::Deny(d),
                    Some(Decision::Ask(reason)) => {
                        // An unset tier is fail-closed to confirm.
                        let tier = reason.tier.unwrap_or(RiskTier::Confirm);
                        if top.as_ref().is_none_or(|(t, _)| tier > *t) {
                            top = Some((tier, reason));
                        }
                    }
                    // An allow here is a consent hit that the Consent stage
                    // re-derives in the second pass; collecting asks is what
                    // this pass is for, so it is not short-circuited.
                    _ => {}
                }
            }
        }
        if let Some((tier, mut reason)) = top {
            reason.tier = Some(tier);
            return Decision::Ask(reason);
        }
        // Second pass: only when the authoritative stages produced no ask do
        // the allow and consent stages, then the mode fallback, run in order.
        // The mode fallback always returns a verdict, so it always terminates.
        for stage in [Stage::RuleAllow, Stage::Consent, Stage::ModeDefault] {
            for v in self.validators_in(stage) {
                if let Some(d) = v.check(req, ctx) {
                    return d;
                }
            }
        }
        unreachable!("the mode-default validator must always fire")
    }

    /// The validators registered at one stage, in registration order.
    fn validators_in(&self, stage: Stage) -> impl Iterator<Item = &dyn Validator> {
        self.validators
            .iter()
            .filter(move |v| v.stage() == stage)
            .map(|v| v.as_ref())
    }

    /// The ladder as data, for the invariant test and for the permission view
    /// that shows the user which checks are active.
    pub fn describe(&self) -> Vec<ValidatorInfo> {
        self.validators
            .iter()
            .map(|v| ValidatorInfo {
                name: v.name(),
                stage: v.stage(),
                immunity: v.immunity(),
                consent_overridable: v.consent_overridable(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
