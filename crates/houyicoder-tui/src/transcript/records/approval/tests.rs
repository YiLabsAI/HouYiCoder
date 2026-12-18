//! The auto-approve countdown and the risk tier it counts down from.
//!
//! The gate reads the whole command and the stored rules and stamps each ask
//! with a risk tier, so the card no longer re-derives a level from the command
//! text. These tests pin the one mapping the card owns: a glance ask counts
//! down, a confirm ask and an ask that carried no tier wait for a human.

use std::time::{Duration, Instant};

use houyicoder_protocol::extension::ENTITLEMENT_TOOL;
use houyicoder_protocol::frontend::permission::{AskSource, RiskTier};

use super::Approval;

fn card(tier: Option<RiskTier>) -> Approval {
    Approval {
        shown_secs: None,
        tool: "bash".into(),
        args: "{}".into(),
        reason: "r".into(),
        source: Some(AskSource::Detection),
        validator: Some("network_egress".into()),
        tier,
        delegation: None,
        containment_note: None,
        selected: 0,
        expanded: false,
        call_id: "c1".into(),
        options: Vec::new(),
        scroll_offset: 0,
        auto_approve_at: None,
        auto_approve_cancelled: false,
    }
}

/// A glance ask counts down; a confirm ask waits for a human press.
#[test]
fn test_tier_drives_countdown() {
    assert!(card(Some(RiskTier::Countdown)).auto_approve_eligible());
    assert!(!card(Some(RiskTier::Confirm)).auto_approve_eligible());
}

/// An ask that carried no tier waits for a human: a level this card cannot
/// read fails closed rather than counting down unclassified work.
#[test]
fn test_missing_tier_holds() {
    assert!(!card(None).auto_approve_eligible());
}

/// An entitlement ask never counts down, even when the gate stamped it a
/// glance: widening the fence to blocked services is a human decision.
#[test]
fn test_entitlement_holds() {
    let mut c = card(Some(RiskTier::Countdown));
    c.tool = ENTITLEMENT_TOOL.into();
    assert!(!c.auto_approve_eligible());
}

/// A glance safety ask counts down but still hides the persistent option: the
/// countdown and the withheld remember answer are independent, so a note write
/// the gate rated a glance lands unattended without offering standing consent.
#[test]
fn test_safety_countdown_hides_remember() {
    let mut c = card(Some(RiskTier::Countdown));
    c.source = Some(AskSource::SystemSafety);
    assert!(c.auto_approve_eligible());
    assert!(c.remember_hidden());
}

/// A glance card starts a countdown; a confirm card does not.
#[test]
fn test_countdown_tier_starts_timer() {
    let mut a = card(Some(RiskTier::Countdown));
    a.start_auto_approve(7);
    assert!(
        a.auto_approve_at.is_some(),
        "a glance card starts the timer"
    );

    let mut b = card(Some(RiskTier::Confirm));
    b.start_auto_approve(7);
    assert!(
        b.auto_approve_at.is_none(),
        "a confirm card never starts the timer"
    );
}

/// A zero delay disables the countdown even for a glance card.
#[test]
fn test_zero_delay_disables() {
    let mut a = card(Some(RiskTier::Countdown));
    a.start_auto_approve(0);
    assert!(a.auto_approve_at.is_none(), "zero delay means no countdown");
}

/// A cursor parked on No by a sticky reject does not start the countdown.
#[test]
fn test_sticky_reject_skips() {
    let mut a = card(Some(RiskTier::Countdown));
    a.selected = 1;
    a.start_auto_approve(7);
    assert!(
        a.auto_approve_at.is_none(),
        "a No cursor does not count down"
    );
}

/// One navigation key cancels the countdown for the life of the card.
#[test]
fn test_cancel_clears_countdown() {
    let mut a = card(Some(RiskTier::Countdown));
    a.start_auto_approve(7);
    a.cancel_auto_approve();
    assert!(a.auto_approve_at.is_none(), "cancel clears the deadline");
    assert!(
        a.auto_approve_cancelled,
        "cancel marks the card as user-touched"
    );
}

/// The countdown reports seconds left and fires once the deadline passes.
#[test]
fn test_auto_approve_fires() {
    let mut a = card(Some(RiskTier::Countdown));
    a.auto_approve_at = Some(Instant::now() + Duration::from_secs(3));
    let now = Instant::now();
    let left = a
        .auto_approve_secs_left(now)
        .expect("a countdown is running");
    assert!(
        (2..=3).contains(&left),
        "about three seconds left, got {left}"
    );
    assert!(!a.auto_approve_expired(now), "not yet expired");
    let later = now + Duration::from_secs(4);
    assert!(a.auto_approve_expired(later), "expired after the deadline");
}
