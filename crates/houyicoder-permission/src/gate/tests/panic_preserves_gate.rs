//! A validator that panics during a decision must not take the gate with it.
//! The decision snapshots the rule set under the lock and runs the pipeline on
//! that snapshot with the lock released, so the mutex is not held when the
//! panic unwinds. The gate is left usable: the rule set still reads, a rule can
//! still be added, and a swapped-in healthy pipeline still decides.

use crate::decision::Decision;
use crate::gate::{DefaultModeGate, ModeGate};
use crate::mode::{PermissionMode, ToolRequest};
use crate::pipeline::{GateCtx, Immunity, Pipeline, Stage, Validator};
use crate::rule::{Effect, Rule, RuleContent};
use crate::store::Scope;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::bash_req;

/// A validator that panics on every check, standing in for a defect in one
/// stage so the test can prove the panic does not poison the gate.
struct PanickingValidator;

impl Validator for PanickingValidator {
    fn name(&self) -> &'static str {
        "panicking"
    }

    fn stage(&self) -> Stage {
        Stage::SystemSafety
    }

    fn immunity(&self) -> Immunity {
        Immunity::ModeImmune
    }

    fn consent_overridable(&self) -> bool {
        false
    }

    fn check(&self, _req: &ToolRequest<'_>, _ctx: &GateCtx<'_>) -> Option<Decision> {
        panic!("validator defect");
    }
}

/// A validator panic unwinds through decide without poisoning the rule lock,
/// so the gate keeps working afterward: rules still read, a rule still adds,
/// and a healthy pipeline still decides.
#[test]
fn test_panic_preserves_gate() {
    let mut gate = DefaultModeGate::with_mode(PermissionMode::Auto);
    gate.pipeline = Pipeline::from_validators(vec![Box::new(PanickingValidator)]);
    let req = bash_req("echo hi");
    let outcome = catch_unwind(AssertUnwindSafe(|| gate.decide(&req)));
    assert!(
        outcome.is_err(),
        "the validator panic unwinds through decide"
    );

    // The rules mutex was not held across the panic, so it is not poisoned.
    let rule = Rule::with_content("bash", RuleContent::Prefix("echo".into()), Effect::Allow)
        .expect("rule")
        .with_scope(Scope::Session);
    assert!(
        gate.add_rule(rule).is_ok(),
        "the rule lock still accepts a rule after the panic"
    );
    assert!(
        !gate.rules().is_empty(),
        "the rule set still reads after the panic"
    );

    // Swap in a healthy ladder on the SAME gate: it decides normally, so the
    // rules mutex this gate already released is usable with no poison.
    gate.pipeline = Pipeline::standard();
    let decision = gate.decide(&bash_req("echo hi"));
    assert!(
        matches!(decision, Decision::Allow(_) | Decision::Ask(_)),
        "a healthy pipeline decides after the earlier panic"
    );
}
