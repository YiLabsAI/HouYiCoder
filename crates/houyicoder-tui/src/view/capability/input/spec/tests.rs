//! Rule spec parsing: the multi-word prefix, the quoted exact match, the :*
//! marker, and the glued and spaced effect forms a user types in the pane.

use super::{PermissionAskTier, PermissionEffect, PermissionRuleContent, parse_rule_spec};

/// A multi-word prefix parses as a prefix of both words, with the effect read
/// from the right and the trailing tier attached to the ask.
#[test]
fn test_multiword_prefix() {
    let spec = parse_rule_spec("bash git push:ask countdown").expect("parses");
    assert_eq!(spec.action, "bash");
    assert_eq!(
        spec.content,
        Some(PermissionRuleContent::Prefix {
            value: "git push".into()
        })
    );
    assert_eq!(spec.effect, PermissionEffect::Ask);
    assert_eq!(spec.tier, Some(PermissionAskTier::Countdown));

    let commit = parse_rule_spec("bash git commit:ask confirm").expect("parses");
    assert_eq!(
        commit.content,
        Some(PermissionRuleContent::Prefix {
            value: "git commit".into()
        })
    );
    assert_eq!(commit.tier, Some(PermissionAskTier::Confirm));
}

/// A quoted scope is an exact match of the words inside the quotes, however
/// many words it holds.
#[test]
fn test_quoted_exact() {
    let spec = parse_rule_spec("bash \"git push\":ask countdown").expect("parses");
    assert_eq!(
        spec.content,
        Some(PermissionRuleContent::Exact {
            value: "git push".into()
        })
    );
    assert_eq!(spec.effect, PermissionEffect::Ask);
    assert_eq!(spec.tier, Some(PermissionAskTier::Countdown));
}

/// A trailing :* marks a prefix and is removed, so the stored value is the bare
/// leading word a command begins with, not a token that never matches.
#[test]
fn test_star_marker_stripped() {
    let spec = parse_rule_spec("bash npm:*:ask countdown").expect("parses");
    assert_eq!(
        spec.content,
        Some(PermissionRuleContent::Prefix {
            value: "npm".into()
        })
    );
    assert_eq!(spec.effect, PermissionEffect::Ask);
    assert_eq!(spec.tier, Some(PermissionAskTier::Countdown));
}

/// The plain shapes still parse: a tool-level effect alone, a tool-level ask
/// with a tier, and a spaced content effect.
#[test]
fn test_plain_shapes() {
    let allow = parse_rule_spec("bash allow").expect("parses");
    assert_eq!(allow.content, None);
    assert_eq!(allow.effect, PermissionEffect::Allow);
    assert_eq!(allow.tier, None);

    let tiered = parse_rule_spec("bash ask:glance").expect("legacy alias parses");
    assert_eq!(tiered.content, None);
    assert_eq!(tiered.effect, PermissionEffect::Ask);
    assert_eq!(tiered.tier, Some(PermissionAskTier::Countdown));

    let spaced = parse_rule_spec("bash git push ask").expect("parses");
    assert_eq!(
        spaced.content,
        Some(PermissionRuleContent::Prefix {
            value: "git push".into()
        })
    );
    assert_eq!(spaced.effect, PermissionEffect::Ask);
}

/// An empty scope or an unterminated quote is refused rather than stored as a
/// rule that matches everything or a rule keyed on a literal quote character.
#[test]
fn test_malformed_scope_rejected() {
    assert!(parse_rule_spec("bash :*:allow").is_err(), "empty prefix");
    assert!(parse_rule_spec("bash \"\" allow").is_err(), "empty exact");
    assert!(
        parse_rule_spec("bash \"unterminated:ask").is_err(),
        "unterminated quote"
    );
}
