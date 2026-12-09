//! Rule spec parsing for the permission rules editor: turns a typed line into
//! a typed rule (action, optional content scope, effect, ask tier).

use super::{PermissionRuleContent, PermissionRuleSpec};
use houyicoder_protocol::frontend::permission::{PermissionAskTier, PermissionEffect};

/// Parse a typed rule spec. Two shapes: action + content:effect (content
/// present) or action + effect (tool-level). Content tier by delimiter: a
/// quoted token is an Exact match, anything else is a Prefix.
pub(crate) fn parse_rule_spec(s: &str) -> Result<PermissionRuleSpec, String> {
    let mut iter = s.split_whitespace();
    let action = iter
        .next()
        .ok_or_else(|| "empty tool name".to_string())?
        .to_string();
    if action.is_empty() {
        return Err("empty tool name".to_string());
    }
    let second = match iter.next() {
        Some(t) => t,
        None => return Err("missing effect (allow, ask, or deny)".to_string()),
    };
    // Two shapes on the second (and optional third) token:
    //   <effect>                  tool-level rule (e.g. "ask")
    //   <content>:<effect>        content-scoped rule (e.g. "git push:*:ask")
    //   <effect>:<tier>           ask tier shorthand (e.g. "ask:glance")
    //   <content>:<effect> plus a trailing <tier> word, e.g.
    //     "git push:* ask glance"
    let mut tier = None;
    let (content, effect_str) = if let Some((head, tail)) = second.rsplit_once(':') {
        if is_effect_word(head) && is_tier_word(tail) {
            // ask:glance / ask:l1 / ask:confirm
            tier = parse_tier(tail);
            (None, head)
        } else if !head.is_empty() && !tail.is_empty() {
            let content = if head.starts_with('"') && head.ends_with('"') && head.len() >= 2 {
                PermissionRuleContent::Exact {
                    value: head[1..head.len() - 1].to_string(),
                }
            } else {
                PermissionRuleContent::Prefix {
                    value: head.to_string(),
                }
            };
            (Some(content), tail)
        } else {
            (None, second)
        }
    } else {
        (None, second)
    };
    let effect = parse_effect(effect_str)?;
    // A trailing tier word after the effect, e.g. "git push:* ask glance".
    if tier.is_none()
        && let Some(t) = iter.next()
        && is_tier_word(t)
    {
        tier = parse_tier(t);
    }
    // A tier selects the countdown a prompt runs under, so it only makes sense
    // on an ask. An allow or deny carrying one would be silently ignored, so
    // drop it here rather than let an odd spec reach the rule set.
    if effect != PermissionEffect::Ask {
        tier = None;
    }
    Ok(PermissionRuleSpec {
        action,
        content,
        effect,
        tier,
    })
}

/// Whether a word names an effect (allow / deny / ask and their synonyms).
fn is_effect_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "allow" | "yes" | "deny" | "reject" | "no" | "ask"
    )
}

/// Whether a word names an ask tier (glance / confirm and their l1 / l2
/// level aliases).
fn is_tier_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "glance" | "l1" | "confirm" | "l2"
    )
}

/// Parse a tier word into its wire form.
fn parse_tier(word: &str) -> Option<PermissionAskTier> {
    match word.to_ascii_lowercase().as_str() {
        "glance" | "l1" => Some(PermissionAskTier::Glance),
        "confirm" | "l2" => Some(PermissionAskTier::Confirm),
        _ => None,
    }
}

/// Parse an effect word into its wire form.
fn parse_effect(word: &str) -> Result<PermissionEffect, String> {
    match word.to_ascii_lowercase().as_str() {
        "allow" | "yes" => Ok(PermissionEffect::Allow),
        "deny" | "reject" | "no" => Ok(PermissionEffect::Reject),
        "ask" => Ok(PermissionEffect::Ask),
        other => Err(format!("unknown effect {other} (allow, ask, or deny)")),
    }
}
