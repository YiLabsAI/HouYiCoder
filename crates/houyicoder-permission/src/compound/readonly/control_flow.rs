//! Bounded expansion of read-only shell loops and conditional clauses.
//!
//! Diagnostic shell snippets often iterate a fixed word list with a loop and
//! test each path inside a conditional branch. Rather than guessing what an
//! unexpanded loop variable might name, this module unrolls small literal
//! loops into concrete segments so every downstream read-only and credential
//! rule judges the exact arguments the shell will pass.

use super::super::{decode_shell_word, shell_word_spans, split_compound};
use super::{find_matching_paren, skip_arithmetic};
use crate::pipeline::detection::strip_quotes;

/// Maximum candidate count a single loop header may list.
const MAX_LOOP_ITEMS: usize = 16;

/// Maximum concrete segments produced after unrolling nested loops.
const MAX_EXPANDED_SEGMENTS: usize = 64;

/// Maximum nested loop depth accepted for static unrolling.
const MAX_LOOP_NESTING: usize = 2;

struct LoopBinding {
    name: String,
    values: Vec<String>,
    derived: Vec<(String, Vec<String>)>,
}

/// A loop scope on the nesting stack: a literal binding whose values unroll
/// into the body, or a transparent marker for a dynamic header whose variable
/// is unknown and stands as an unknown operand in the body.
type LoopScope = Option<LoopBinding>;

/// Expand literal loop and conditional structure across compound segments,
/// returning concrete command segments ready for per-segment classification.
/// Returns None when a header uses dynamic expansion the rules cannot follow,
/// exceeds the unrolling bound, or leaves an unclosed block.
///
/// Three header forms are handled. A literal for-in loop unrolls into its
/// concrete values. A for-in loop whose item list is one command substitution
/// runs over an unknown list: the substitution body is judged read-only and the
/// loop variable stands as an unknown operand, so a read in the body still
/// reads and a write still asks. A while-read header reads a line into one
/// variable the same way. A standalone assignment whose value expands a command
/// substitution contributes that body to the judgment.
pub(crate) fn expand_readonly_clauses(segments: &[&str]) -> Option<Vec<String>> {
    let mut scopes: Vec<LoopScope> = Vec::new();
    let mut expanded: Vec<String> = Vec::new();

    for &raw_seg in segments {
        let seg = peel_leading_keywords(raw_seg.trim());
        if seg.is_empty() || seg == "fi" {
            continue;
        }
        if seg == "done" {
            scopes.pop()?;
            continue;
        }
        if let Some(binding) = parse_for_header(seg) {
            if scopes.len() >= MAX_LOOP_NESTING {
                return None;
            }
            scopes.push(Some(binding));
            continue;
        }
        if let Some(bodies) = parse_dynamic_for_header(seg) {
            if scopes.len() >= MAX_LOOP_NESTING {
                return None;
            }
            push_bodies(&mut expanded, &bodies)?;
            scopes.push(None);
            continue;
        }
        if parse_while_read_header(seg) {
            if scopes.len() >= MAX_LOOP_NESTING {
                return None;
            }
            scopes.push(None);
            continue;
        }
        if let Some(active) = scopes.last_mut().and_then(|scope| scope.as_mut())
            && let Some((derived_name, derived_vals)) = parse_tmpdir_derivation(seg, active)
        {
            active.derived.push((derived_name, derived_vals));
            continue;
        }
        if let Some(bodies) = parse_assignment_clause(seg) {
            push_bodies(&mut expanded, &bodies)?;
            continue;
        }
        let concrete = instantiate_scopes(seg, &scopes)?;
        if expanded.len().saturating_add(concrete.len()) > MAX_EXPANDED_SEGMENTS {
            return None;
        }
        expanded.extend(concrete);
    }

    if !scopes.is_empty() || expanded.is_empty() {
        return None;
    }
    Some(expanded)
}

/// Split each substitution body into its own concrete segments and append
/// them, bounded by the expansion cap so a header cannot unroll unboundedly.
fn push_bodies(expanded: &mut Vec<String>, bodies: &[String]) -> Option<()> {
    for body in bodies {
        for seg in split_compound(body) {
            if expanded.len() >= MAX_EXPANDED_SEGMENTS {
                return None;
            }
            expanded.push(seg);
        }
    }
    Some(())
}

/// Strip leading conditional and loop body keywords from the front of a
/// segment.
fn peel_leading_keywords(mut seg: &str) -> &str {
    loop {
        let trimmed = seg.trim_start();
        let Some(end) = trimmed.find(char::is_whitespace) else {
            return trimmed;
        };
        let head = &trimmed[..end];
        if matches!(head, "do" | "if" | "then" | "elif" | "else") {
            seg = &trimmed[end..];
        } else {
            return trimmed;
        }
    }
}

/// Parse a literal for-in loop header over plain word items.
fn parse_for_header(seg: &str) -> Option<LoopBinding> {
    let spans = shell_word_spans(seg);
    if spans.len() < 4 || spans[0] != "for" || spans[2] != "in" {
        return None;
    }
    let var = spans[1];
    if !is_safe_loop_identifier(var) {
        return None;
    }
    let item_spans = &spans[3..];
    if item_spans.is_empty() || item_spans.len() > MAX_LOOP_ITEMS {
        return None;
    }
    let mut values = Vec::with_capacity(item_spans.len());
    for &raw in item_spans {
        if raw.contains(['*', '?', '[', ']', '<', '>', '(', ')']) {
            return None;
        }
        let decoded = decode_shell_word(raw)?;
        if decoded.is_empty() || decoded.chars().any(char::is_whitespace) {
            return None;
        }
        values.push(decoded);
    }
    Some(LoopBinding {
        name: var.to_string(),
        values,
        derived: Vec::new(),
    })
}

/// Recognize a for-in header whose item list is a single command substitution,
/// returning that substitution's body for its own read-only judgment. The loop
/// then surveys an unknown list; the body uses the variable as an unknown
/// operand, where a read command still reads and a write still asks.
fn parse_dynamic_for_header(seg: &str) -> Option<Vec<String>> {
    let rest = seg.strip_prefix("for ")?;
    let (var, after) = rest.split_once(char::is_whitespace)?;
    if !is_safe_loop_identifier(var) {
        return None;
    }
    let after = after.trim_start();
    let expr = after.strip_prefix("in")?;
    if !expr.starts_with(char::is_whitespace) {
        return None;
    }
    let body = single_command_substitution(expr.trim())?;
    Some(vec![body])
}

/// The body of an expression that is exactly one command substitution and
/// nothing else. None when the expression carries a literal alongside it or is
/// arithmetic, process substitution, or unbalanced.
fn single_command_substitution(expr: &str) -> Option<String> {
    let chars: Vec<char> = expr.chars().collect();
    if chars.first() != Some(&'$') || chars.get(1) != Some(&'(') || chars.get(2) == Some(&'(') {
        return None;
    }
    let end = find_matching_paren(&chars, 1)?;
    if end + 1 != chars.len() {
        return None;
    }
    Some(chars[2..end].iter().collect())
}

/// Recognize a while-read header, which assigns one variable from a line of
/// standard input. The header itself touches no file, so the body is judged
/// with that variable standing as an unknown operand.
fn parse_while_read_header(seg: &str) -> bool {
    let Some(rest) = seg.strip_prefix("while ") else {
        return false;
    };
    let spans = shell_word_spans(rest);
    if spans.first() != Some(&"read") {
        return false;
    }
    let mut names = Vec::new();
    for span in &spans[1..] {
        if span.starts_with('-') {
            continue;
        }
        if span.contains(['$', '`', '(', ')', '*', '?', '[', ']']) {
            return false;
        }
        names.push(*span);
    }
    names.len() == 1 && is_safe_loop_identifier(names[0])
}

/// Recognize a standalone assignment whose value expands a command
/// substitution, returning those bodies to judge read-only. A bare assignment
/// with no substitution, and an assignment that leads a command, are left to
/// the segment rule.
fn parse_assignment_clause(seg: &str) -> Option<Vec<String>> {
    let eq = seg.find('=')?;
    let name = &seg[..eq];
    if !is_safe_loop_identifier(name) {
        return None;
    }
    let value = &seg[eq + 1..];
    // The value must be one logical word with no operator glued to it: a
    // top-level space starts a second word that leads a command, and a
    // top-level redirect truncates or creates a file the assignment alone is
    // not judged on. Either makes this something other than a lone assignment.
    if has_top_level(value, char::is_whitespace) || has_top_level(value, |c| c == '<' || c == '>') {
        return None;
    }
    let bodies = command_substitution_bodies(value)?;
    if bodies.is_empty() {
        return None;
    }
    Some(bodies)
}

/// Whether text carries a matching character outside quotes, command
/// substitutions, and grouping parens. A character inside a substitution is not
/// top level: the substitution body is judged on its own.
fn has_top_level(text: &str, matches: impl Fn(char) -> bool) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            _ if in_single || in_double => {
                if in_double && c == '\\' {
                    i += 1;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                depth += 1;
                i += 1;
            }
            '`' => {
                if let Some(rel) = chars[i + 1..].iter().position(|&ch| ch == '`') {
                    i += 1 + rel;
                }
            }
            '(' => depth += 1,
            ')' => depth -= 1,
            c if depth == 0 && matches(c) => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Every command substitution body in text, in order. Arithmetic expansion
/// runs no command and carries no body; an unbalanced form fails closed.
fn command_substitution_bodies(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut bodies = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            i += 2;
            continue;
        }
        if c == '$' && chars.get(i + 1) == Some(&'(') && chars.get(i + 2) == Some(&'(') {
            i = skip_arithmetic(&chars, i)?;
            continue;
        }
        if c == '$' && chars.get(i + 1) == Some(&'(') {
            let end = find_matching_paren(&chars, i + 1)?;
            bodies.push(chars[i + 2..end].iter().collect());
            i = end + 1;
            continue;
        }
        if c == '`' {
            let rel = chars[i + 1..].iter().position(|&ch| ch == '`')?;
            let end = i + 1 + rel;
            bodies.push(chars[i + 1..end].iter().collect());
            i = end + 1;
            continue;
        }
        i += 1;
    }
    Some(bodies)
}

/// Recognize a temporary-directory path derivation inside a loop over plain
/// child file names so log-inspection loops can address session temporary
/// files.
fn parse_tmpdir_derivation(seg: &str, scope: &LoopBinding) -> Option<(String, Vec<String>)> {
    let spans = shell_word_spans(seg);
    if spans.len() != 1 {
        return None;
    }
    let (lhs, rhs_raw) = spans[0].split_once('=')?;
    if !is_safe_loop_identifier(lhs) || lhs == scope.name {
        return None;
    }
    let rhs = strip_quotes(rhs_raw);
    let plain_pat = format!("$TMPDIR/${}", scope.name);
    let braced_pat = format!("${{TMPDIR}}/${{{}}}", scope.name);
    let mixed_a = format!("${{TMPDIR}}/${}", scope.name);
    let mixed_b = format!("$TMPDIR/${{{}}}", scope.name);
    if rhs != plain_pat && rhs != braced_pat && rhs != mixed_a && rhs != mixed_b {
        return None;
    }
    if !scope.values.iter().all(|v| is_plain_child_name(v)) {
        return None;
    }
    let mapped = scope
        .values
        .iter()
        .map(|v| format!("$TMPDIR/{v}"))
        .collect();
    Some((lhs.to_string(), mapped))
}

fn is_plain_child_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains([
            '/', '\\', '*', '?', '[', ']', '$', '`', '(', ')', ';', '|', '&',
        ])
}

fn is_safe_loop_identifier(name: &str) -> bool {
    if name.is_empty()
        || matches!(
            name,
            "TMPDIR"
                | "TMPPREFIX"
                | "PATH"
                | "IFS"
                | "HOME"
                | "BASH_ENV"
                | "ENV"
                | "CDPATH"
                | "GLOBIGNORE"
                | "SHELLOPTS"
                | "BASHOPTS"
        )
        || name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || name.starts_with("GIT_")
    {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn instantiate_scopes(seg: &str, scopes: &[LoopScope]) -> Option<Vec<String>> {
    let mut current = vec![seg.to_string()];
    for scope in scopes {
        let Some(scope) = scope else {
            continue;
        };
        let mut next = Vec::with_capacity(current.len().saturating_mul(scope.values.len()));
        for template in &current {
            for (idx, val) in scope.values.iter().enumerate() {
                let mut rendered = replace_shell_var(template, &scope.name, val);
                for (d_name, d_vals) in &scope.derived {
                    if let Some(d_val) = d_vals.get(idx) {
                        rendered = replace_shell_var(&rendered, d_name, d_val);
                    }
                }
                next.push(rendered);
                if next.len() > MAX_EXPANDED_SEGMENTS {
                    return None;
                }
            }
        }
        current = next;
    }
    Some(current)
}

/// Replace dollar-prefixed and brace-wrapped occurrences of name outside
/// single quotes when name is not followed by another identifier character.
fn replace_shell_var(text: &str, name: &str, replacement: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let name_chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(text.len() + replacement.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' && !in_double {
            in_single = !in_single;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            out.push(c);
            i += 1;
            continue;
        }
        if in_double && c == '\\' {
            out.push(c);
            if let Some(&next) = chars.get(i + 1) {
                out.push(next);
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if !in_single && c == '$' {
            if chars.get(i + 1) == Some(&'{') {
                let start = i + 2;
                let end = start + name_chars.len();
                if chars.get(start..end) == Some(name_chars.as_slice())
                    && chars.get(end) == Some(&'}')
                {
                    out.push_str(replacement);
                    i = end + 1;
                    continue;
                }
            } else {
                let start = i + 1;
                let end = start + name_chars.len();
                let boundary_ok = chars
                    .get(end)
                    .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || *ch == '_'));
                if chars.get(start..end) == Some(name_chars.as_slice()) && boundary_ok {
                    out.push_str(replacement);
                    i = end;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}
