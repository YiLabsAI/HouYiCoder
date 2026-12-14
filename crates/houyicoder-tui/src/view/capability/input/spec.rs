//! Rule spec parsing for the permission rules editor: turns a typed line into
//! a typed rule (action, optional content scope, effect, ask tier).

use super::{PermissionRuleContent, PermissionRuleSpec};
use houyicoder_protocol::frontend::permission::{PermissionAskTier, PermissionEffect};

/// Parse a typed rule spec. The action is the first word. What follows is read
/// from the right: an optional trailing tier word, then the effect, and
/// everything left of the effect is the content scope. The effect ends the spec
/// either glued to the content with a colon (git push:ask) or as its own word
/// (git push ask). A content scope is a Prefix unless it is quoted, which makes
/// it an Exact match.
///
/// The content may name several words (git push, git commit) and may carry a
/// trailing :* to say the command starts with those words; the marker is
/// stripped so the stored value is the leading words a command begins with,
/// not a token that never matches. Examples that parse:
///   bash allow                      a tool-level allow
///   bash ask:glance                 a tool-level ask with a countdown
///   bash "git push":ask glance      an exact command asks and counts down
///   bash npm:*:ask glance           any npm command asks and counts down
pub(crate) fn parse_rule_spec(s: &str) -> Result<PermissionRuleSpec, String> {
    let s = s.trim();
    let (action, rest) = match s.split_once(char::is_whitespace) {
        Some((action, rest)) => (action, rest.trim()),
        None => (s, ""),
    };
    if action.is_empty() {
        return Err("empty tool name".to_string());
    }
    if rest.is_empty() {
        return Err("missing effect (allow, ask, or deny)".to_string());
    }
    let mut rest = rest.to_string();
    let mut tier = None;
    // A tier glued to the effect by a colon, such as ask:glance.
    if let Some((head, tail)) = rest.rsplit_once(':')
        && is_tier_word(tail)
    {
        tier = parse_tier(tail);
        rest = head.trim().to_string();
    }
    // A tier as its own trailing word, such as "git push:ask glance".
    if tier.is_none()
        && let Some((head, tail)) = rest.rsplit_once(char::is_whitespace)
        && is_tier_word(tail)
    {
        tier = parse_tier(tail);
        rest = head.trim().to_string();
    }
    // The effect ends what is left: glued to the content with a colon
    // (content:effect), standing as the whole remainder (a tool-level effect),
    // or trailing as its own word (content effect).
    let (content_raw, effect_word) = if let Some((head, tail)) = rest.rsplit_once(':')
        && is_effect_word(tail)
    {
        (head.trim().to_string(), tail.to_string())
    } else if is_effect_word(rest.trim()) {
        (String::new(), rest.trim().to_string())
    } else if let Some((head, tail)) = rest.rsplit_once(char::is_whitespace)
        && is_effect_word(tail)
    {
        (head.trim().to_string(), tail.to_string())
    } else {
        // Nothing reads as an effect, so parse_effect reports the same unknown
        // word the trailing token names.
        (String::new(), rest.trim().to_string())
    };
    let effect = parse_effect(&effect_word)?;
    let content = if content_raw.is_empty() {
        None
    } else {
        Some(parse_content(&content_raw)?)
    };
    // A tier selects the countdown a prompt runs under, so it only makes sense
    // on an ask. An allow or deny carrying one would be silently ignored, so
    // drop it here rather than let an odd spec reach the rule set.
    if effect != PermissionEffect::Ask {
        tier = None;
    }
    Ok(PermissionRuleSpec {
        action: action.to_string(),
        content,
        effect,
        tier,
    })
}

/// Read a content scope from its typed words. A trailing :* marks the scope as
/// a prefix and is removed, so the value is the bare leading words. A quoted
/// scope is an exact match of the words inside the quotes; anything else is a
/// prefix of the typed words. An empty scope, or a quote that is opened and not
/// closed, is refused rather than stored as a rule that matches everything or a
/// rule keyed on a literal quote character.
fn parse_content(raw: &str) -> Result<PermissionRuleContent, String> {
    let raw = raw.trim();
    let bare = raw.strip_suffix(":*").map(str::trim_end).unwrap_or(raw);
    if bare.starts_with('"') {
        if bare.len() < 2 || !bare.ends_with('"') {
            return Err("unterminated quote in the command scope".to_string());
        }
        let value = bare[1..bare.len() - 1].to_string();
        if value.is_empty() {
            return Err("empty command scope".to_string());
        }
        return Ok(PermissionRuleContent::Exact { value });
    }
    if bare.is_empty() {
        return Err("empty command scope".to_string());
    }
    Ok(PermissionRuleContent::Prefix {
        value: bare.to_string(),
    })
}

/// Whether a word names an effect (allow / deny / ask and their synonyms).
fn is_effect_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "allow" | "yes" | "deny" | "reject" | "no" | "ask"
    )
}

/// Whether a word names an ask tier (countdown / confirm and legacy aliases).
fn is_tier_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "countdown" | "glance" | "l1" | "confirm" | "l2"
    )
}

/// Parse a tier word into its wire form.
fn parse_tier(word: &str) -> Option<PermissionAskTier> {
    match word.to_ascii_lowercase().as_str() {
        "countdown" | "glance" | "l1" => Some(PermissionAskTier::Countdown),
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

#[cfg(test)]
mod tests;
