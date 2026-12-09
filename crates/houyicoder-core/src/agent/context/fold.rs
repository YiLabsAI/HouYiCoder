//! Compact stand-ins for inline tool payloads.
//!
//! A tool result or a call's arguments lives inline in the event log, below
//! the size that externalizes it. Once a payload is old enough, the assembly
//! carries a folded form with its head, tail, size, and how to read the
//! rest; the log keeps the full payload, so nothing is lost.

//! Folding happens only inside a fold window, opened when the provider's
//! cache already lost the prefix or when context pressure pays for the one
//! rewrite. The planner folds every eligible payload at once and records the
//! decisions, so later assemblies reproduce the same bytes.

use serde_json::Value;

/// Inline results larger than this (serialized bytes) are worth folding.
/// Set above the folded form's own size so every fold is a net saving.
pub(crate) const FOLD_RESULT_MIN_BYTES: u64 = 768;

/// Call arguments larger than this are worth folding.
pub(crate) const FOLD_ARGS_MIN_BYTES: u64 = 1_024;

/// The most recent assistant rounds are never folded, whatever the age
/// signals say: the model is still working inside them.
pub(crate) const FOLD_PROTECTED_TURNS: u32 = 20;

/// A superseded payload may fold this many rounds back: a later answered call
/// already replaced it, so the content is known stale.
pub(crate) const FOLD_SUPERSEDED_TURNS: u32 = 6;

/// Characters of head and tail kept in a folded form. Small enough that
/// the two edges plus the JSON shell stay well under the minimum payload
/// size, so no fold ever makes the request larger.
const FOLD_EDGE_CHARS: usize = 150;

/// Decision-key prefixes: a folded result and a folded call's arguments.
const RESULT_PREFIX: &str = "result:";
const ARGS_PREFIX: &str = "args:";

/// The durable label a fold decision carries.
pub(crate) const FOLD_LABEL: &str = "fold";

/// Which inline payload a fold decision names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PayloadKind {
    /// A tool result's output.
    Result,
    /// A mutating call's arguments.
    Arguments,
}

impl PayloadKind {
    /// The decision key for this payload.
    pub(crate) fn key(self, call_id: &str) -> String {
        match self {
            Self::Result => format!("{RESULT_PREFIX}{call_id}"),
            Self::Arguments => format!("{ARGS_PREFIX}{call_id}"),
        }
    }

    /// The smallest payload worth folding, in serialized bytes.
    pub(crate) fn min_bytes(self) -> u64 {
        match self {
            Self::Result => FOLD_RESULT_MIN_BYTES,
            Self::Arguments => FOLD_ARGS_MIN_BYTES,
        }
    }
}

/// Whether a payload may fold: big enough to buy room, outside the protected
/// rounds, and either old enough or superseded.
pub(crate) fn eligible(
    kind: PayloadKind,
    tool: &str,
    bytes: u64,
    age_in_turns: u32,
    is_superseded: bool,
) -> bool {
    let old_enough = age_in_turns >= FOLD_PROTECTED_TURNS;
    let stale = is_superseded && age_in_turns >= FOLD_SUPERSEDED_TURNS;
    if bytes < kind.min_bytes() || !(old_enough || stale) {
        return false;
    }
    match kind {
        PayloadKind::Result => true,
        PayloadKind::Arguments => is_mutation(tool),
    }
}

/// The mutating tools whose arguments a fold may replace.
fn is_mutation(tool: &str) -> bool {
    matches!(tool, "write" | "edit" | "multiedit")
}

/// The compact folded form for a tool result. It names the tool and the
/// call so the model can ask for the content again, and keeps the head and
/// tail so the shape of the answer stays visible.
pub(crate) fn folded_result(tool: &str, call_id: &str, bytes: u64, output: &Value) -> Value {
    let text = output.to_string();
    serde_json::json!({
        "folded": true,
        "tool": tool,
        "call_id": call_id,
        "bytes": bytes,
        "head": edge(&text, false),
        "tail": edge(&text, true),
        "hint": "folded out of the request to save room; read it again with conversation_search using this call_id",
    })
}

/// The compact folded form for a call's arguments.
pub(crate) fn folded_args(tool: &str, call_id: &str, bytes: u64, input: &Value) -> Value {
    let text = input.to_string();
    serde_json::json!({
        "folded": true,
        "tool": tool,
        "call_id": call_id,
        "bytes": bytes,
        "head": edge(&text, false),
        "tail": edge(&text, true),
        "hint": "folded out of the request to save room; read them again with conversation_search using this call_id",
    })
}

/// The first or last FOLD_EDGE_CHARS of a payload, cut on a character
/// boundary.
fn edge(text: &str, tail: bool) -> String {
    let chars = text.chars().count();
    if chars <= FOLD_EDGE_CHARS * 2 {
        // The whole text fits one preview window. Returning it for both
        // head and tail would duplicate it and bloat the folded form, so only
        // the head carries it; the tail stays empty.
        if tail {
            return String::new();
        }
        return text.to_string();
    }
    if tail {
        text.chars().skip(chars - FOLD_EDGE_CHARS).collect()
    } else {
        text.chars().take(FOLD_EDGE_CHARS).collect()
    }
}
