//! Prompt-side rendering of active rules, memory indexes, and read-only child
//! memory blocks under explicit token budgets.

use std::cmp::Reverse;
use std::collections::HashMap;

use houyicoder_api::memory::MemoryProvider;
use houyicoder_context::{
    MemoryScope, MemorySummary, MemoryType, is_cjk, memory_index_row, render_memory_index_groups,
    tokens_for,
};

/// Maximum number of memories the system prompt index carries.
pub(crate) const INDEX_ENTRY_CAP: usize = 200;

/// Token budget for the injected memory index.
pub(crate) const INDEX_TOKEN_BUDGET: usize = 4_000;

/// Token budget for the active rules section.
pub(crate) const ACTIVE_RULES_TOKEN_BUDGET: usize = 1_600;

/// Token cap for one compact active rule card.
pub(crate) const RULE_CARD_TOKEN_BUDGET: usize = 80;

pub(crate) fn format_rule_card(key: &str, content: &str) -> String {
    let card = rule_card_text(content);
    format!("- [{key}] {card}\n")
}

fn rule_card_text(body: &str) -> String {
    let first = body
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut compact = String::with_capacity(first.len().min(320));
    let mut pending_space = false;
    for c in first.chars() {
        if c.is_control() || c.is_whitespace() {
            if !compact.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                compact.push(' ');
                pending_space = false;
            }
            compact.push(c);
        }
    }
    let mut cjk = 0usize;
    let mut other = 0usize;
    let mut end_byte = compact.len();
    let mut last_char = None;
    let mut next_char = None;
    for (idx, c) in compact.char_indices() {
        let next_cjk = cjk + usize::from(is_cjk(c));
        let next_other = other + usize::from(!is_cjk(c));
        if next_cjk + next_other.div_ceil(4) > RULE_CARD_TOKEN_BUDGET {
            end_byte = idx;
            next_char = Some(c);
            break;
        }
        cjk = next_cjk;
        other = next_other;
        last_char = Some(c);
    }
    if end_byte < compact.len() {
        if last_char.is_some_and(|c| c.is_ascii_alphanumeric())
            && next_char.is_some_and(|c| c.is_ascii_alphanumeric())
            && let Some(space) = compact[..end_byte].rfind(' ')
        {
            end_byte = space;
        }
        compact.truncate(end_byte);
        let trimmed_len = compact.trim_end().len();
        compact.truncate(trimmed_len);
    }
    compact
}

/// Render the injected index under one token budget, prioritizing explicit
/// scopes before automatic entries. Keys stored in more than one scope carry
/// their scope tag so memory_read callers can pass scope without hitting an
/// ambiguity error first.
pub(crate) fn render_index(summaries: &[MemorySummary]) -> String {
    let mut key_counts: HashMap<&str, usize> = HashMap::new();
    for summary in summaries {
        *key_counts.entry(summary.key.as_str()).or_default() += 1;
    }
    let mut selected: Vec<(&MemorySummary, String)> = Vec::new();
    let mut used = 0usize;
    for scope in [MemoryScope::User, MemoryScope::Project, MemoryScope::Auto] {
        for summary in summaries.iter().filter(|s| s.scope == scope) {
            if selected.len() >= INDEX_ENTRY_CAP {
                break;
            }
            let desc = if key_counts.get(summary.key.as_str()).copied().unwrap_or(0) > 1 {
                if summary.description.is_empty() {
                    format!("[scope: {}]", summary.scope.as_label())
                } else {
                    format!(
                        "{} [scope: {}]",
                        summary.description,
                        summary.scope.as_label()
                    )
                }
            } else {
                summary.description.clone()
            };
            let cost = tokens_for(&format!("{}\n", memory_index_row(&summary.key, &desc)));
            if used + cost > INDEX_TOKEN_BUDGET {
                break;
            }
            used += cost;
            selected.push((summary, desc));
        }
    }
    render_memory_index_groups(
        selected
            .iter()
            .map(|(summary, desc)| (summary.memory_type, summary.key.as_str(), desc.as_str())),
    )
}

pub(crate) fn render_active_rules(memory: &dyn MemoryProvider) -> Option<String> {
    let summaries = memory.list_memories();
    let stats: HashMap<String, _> = memory
        .read_recall_stats()
        .into_iter()
        .map(|s| (s.key.clone(), s))
        .collect();

    let mut candidates: Vec<&MemorySummary> = summaries
        .iter()
        .filter(|s| {
            if s.scope == MemoryScope::Auto || s.memory_type != MemoryType::Feedback {
                return false;
            }
            if s.scope == MemoryScope::User {
                return true;
            }
            let stat = stats.get(&s.key);
            let violations = stat.map(|r| r.gate_violations).unwrap_or(0);
            let hits = stat.map(|r| r.recall_hits).unwrap_or(0);
            let occurrences = stat.map(|r| r.occurrences).unwrap_or(1);
            violations >= 1 || hits >= 3 || occurrences >= 2
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by_key(|s| {
        let stat = stats.get(&s.key);
        let violations = stat.map(|r| r.gate_violations).unwrap_or(0);
        let hits = stat.map(|r| r.recall_hits).unwrap_or(0);
        let occurrences = stat.map(|r| r.occurrences).unwrap_or(1);
        Reverse((violations, hits, occurrences, s.mtime_secs))
    });

    let mut out = String::new();
    let mut used = 0usize;
    for s in candidates {
        let content = memory
            .show_memory_in_scope(&s.key, s.scope)
            .map(|e| e.content)
            .unwrap_or_else(|| s.description.clone());
        let line = format_rule_card(&s.key, &content);
        let cost = tokens_for(&line);
        if used + cost > ACTIVE_RULES_TOKEN_BUDGET {
            break;
        }
        used += cost;
        out.push_str(&line);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Render the active rules and memory index block for a read-only sub-agent.
pub fn render_child_memory(memory: &dyn MemoryProvider) -> Option<String> {
    let summaries = memory.list_memories();
    if summaries.is_empty() {
        return None;
    }
    let mut out = String::new();
    if let Some(rules) = render_active_rules(memory) {
        out.push_str("# Active Rules\n\n");
        out.push_str(&rules);
    }
    let idx = render_index(&summaries);
    if !idx.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("## Memory index\n\n");
        out.push_str(&idx);
    }
    if out.is_empty() { None } else { Some(out) }
}
