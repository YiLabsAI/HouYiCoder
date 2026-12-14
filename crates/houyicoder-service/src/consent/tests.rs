//! The consent audit trail's tier labels.

use super::*;

/// Each risk tier maps to the lowercase label the durable audit log stores,
/// so a reader of the trail sees the level without decoding the enum. Every
/// branch is covered because a new tier added to the enum must earn a label.
#[test]
fn test_tier_label_spells_level() {
    assert_eq!(tier_label(RiskTier::Silent), "silent");
    assert_eq!(tier_label(RiskTier::Countdown), "countdown");
    assert_eq!(tier_label(RiskTier::Confirm), "confirm");
}
