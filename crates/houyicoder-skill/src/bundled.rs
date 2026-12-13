//! Built-in skills compiled into the binary.
//!
//! Shipping built-in skills as embedded static text keeps runtime skill
//! directories untracked in Git, avoiding conflicts with sandbox write-deny
//! fences during worktree checkouts while allowing disk skills at any level
//! to override a built-in by name.

use std::path::Path;

use super::definition::{
    SkillBodySource, SkillDefinition, SkillFamily, SkillProvenance, SkillSource,
};
use super::parse::parse_skill_with_source;

const DEEP_REVIEW_MD: &str = include_str!("bundled/deep-review.md");
const SKILLIFY_MD: &str = include_str!("bundled/skillify.md");

const BUNDLED_SPECS: &[(&str, &str)] =
    &[("deep-review", DEEP_REVIEW_MD), ("skillify", SKILLIFY_MD)];

/// Parse all built-in skills compiled into the binary.
pub fn bundled_skills() -> Vec<SkillDefinition> {
    let mut out = Vec::with_capacity(BUNDLED_SPECS.len());
    for &(name, raw) in BUNDLED_SPECS {
        let source = SkillSource::new(SkillFamily::Houyi, SkillProvenance::Managed);
        if let Ok(def) = parse_skill_with_source(
            raw,
            name,
            Path::new(""),
            SkillBodySource::Bundled(raw),
            source,
        ) {
            out.push(def);
        }
    }
    out
}

#[cfg(test)]
mod tests;
